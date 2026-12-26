//! Recursive descent: one function for each rule of the grammar.

use std::mem;
use std::ops::Range;

use super::ast::{
    ColumnConstraint, ColumnDef, CreateIndex, CreateTable, Delete, ExplainMode, Expr, FromTable,
    IndexedColumn, Insert, InsertSource, OnConflict, OrderBy, ResultColumn, Select, Statement,
    TableConstraint, TransactionMode, Update,
};
use super::lexer::{Token, tokenize};
use super::{NOT_AN_ALIAS, RESERVED, contains};
use crate::{Error, Result, Value};

/// Reads SQL statements, which a `;` separates.
///
/// # Errors
///
/// Returns [`Error::Syntax`] if the text is not SQL, and [`Error::Unsupported`] if it uses
/// a part of SQL that liteRust does not have.
///
/// # Examples
///
/// ```
/// let statements = literust::sql::parse("SELECT 1 + 2 * 3")?;
/// assert_eq!(statements[0].to_string(), "SELECT (1 + (2 * 3))");
/// # Ok::<(), literust::Error>(())
/// ```
pub fn parse(sql: &str) -> Result<Vec<Statement>> {
    let mut parser = Parser {
        sql,
        tokens: tokenize(sql)?,
        at: 0,
        depth: 0,
        height: 0,
    };
    let mut statements = Vec::new();
    loop {
        while parser.eat_symbol(";") {}
        if *parser.peek() == Token::End {
            return Ok(statements);
        }
        statements.push(parser.statement()?);
        if *parser.peek() != Token::End && !parser.is_symbol(";") {
            return Err(parser.unexpected("the end of the statement"));
        }
    }
}

/// Returns true if the token can be a name in at least one place.
pub(super) fn is_name(token: &Token<'_>) -> bool {
    match token {
        Token::Word(word) => !contains(&RESERVED, word),
        Token::QuotedName(_) | Token::String(_) => true,
        _ => false,
    }
}

pub(super) struct Parser<'sql> {
    sql: &'sql str,
    /// The tokens with their place in the text. The last one is [`Token::End`].
    tokens: Vec<(Token<'sql>, Range<usize>)>,
    at: usize,
    /// How many expressions are open at this point.
    pub(super) depth: usize,
    /// The height of the tallest expression inside the one that is open.
    pub(super) height: usize,
}

/// Moving through the tokens.
impl<'sql> Parser<'sql> {
    pub(super) fn peek(&self) -> &Token<'sql> {
        &self.tokens[self.at].0
    }

    /// Returns the token that comes `distance` tokens after the next one.
    pub(super) fn peek_after(&self, distance: usize) -> &Token<'sql> {
        let last = self.tokens.len() - 1;
        &self.tokens[last.min(self.at + distance)].0
    }

    /// Returns the next token and moves past it. The end stays where it is.
    pub(super) fn advance(&mut self) -> Token<'sql> {
        let token = mem::replace(&mut self.tokens[self.at].0, Token::End);
        if self.at + 1 < self.tokens.len() {
            self.at += 1;
        }
        token
    }

    pub(super) fn is_keyword(&self, keyword: &str) -> bool {
        matches!(self.peek(), Token::Word(word) if word.eq_ignore_ascii_case(keyword))
    }

    pub(super) fn is_symbol(&self, symbol: &str) -> bool {
        matches!(self.peek(), Token::Symbol(found) if *found == symbol)
    }

    pub(super) fn eat_keyword(&mut self, keyword: &str) -> bool {
        let found = self.is_keyword(keyword);
        if found {
            self.advance();
        }
        found
    }

    pub(super) fn eat_symbol(&mut self, symbol: &str) -> bool {
        let found = self.is_symbol(symbol);
        if found {
            self.advance();
        }
        found
    }

    pub(super) fn expect_keyword(&mut self, keyword: &str) -> Result<()> {
        if self.eat_keyword(keyword) {
            return Ok(());
        }
        Err(self.unexpected(keyword))
    }

    pub(super) fn expect_symbol(&mut self, symbol: &str) -> Result<()> {
        if self.eat_symbol(symbol) {
            return Ok(());
        }
        Err(self.unexpected(symbol))
    }

    /// The error for a next token that does not fit.
    pub(super) fn unexpected(&self, expected: &str) -> Error {
        match &self.sql[self.tokens[self.at].1.clone()] {
            "" => self.error(format!("expected {expected}, but the text ends")),
            found => self.error(format!("expected {expected}, but found {found}")),
        }
    }

    /// An error at the place of the next token.
    pub(super) fn error(&self, message: impl Into<String>) -> Error {
        Error::syntax(message, self.tokens[self.at].1.start)
    }

    /// Returns an error if the next word starts something that liteRust does not have.
    pub(super) fn refuse(&self, keywords: &[&str], feature: &'static str) -> Result<()> {
        if keywords.iter().any(|keyword| self.is_keyword(keyword)) {
            return Err(Error::Unsupported(feature));
        }
        Ok(())
    }

    /// `WINDOW` is also a valid name, so only `WINDOW name AS` is the start of a window.
    fn refuse_window(&self) -> Result<()> {
        if matches!(self.peek_after(2), Token::Word(word) if word.eq_ignore_ascii_case("AS")) {
            self.refuse(&["WINDOW"], "window functions")?;
        }
        Ok(())
    }

    /// Reads one or more items with a comma between them.
    pub(super) fn list<T>(&mut self, item: impl Fn(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let mut items = vec![item(self)?];
        while self.eat_symbol(",") {
            items.push(item(self)?);
        }
        Ok(items)
    }
}

/// Names.
impl Parser<'_> {
    /// Reads a name. SQLite also accepts a text in single quotes here.
    pub(super) fn name(&mut self) -> Result<String> {
        let name = match self.peek() {
            Token::Word(word) if !contains(&RESERVED, word) => (*word).to_owned(),
            Token::QuotedName(name) | Token::String(name) => name.clone(),
            _ => return Err(self.unexpected("a name")),
        };
        self.advance();
        Ok(name)
    }

    /// Returns true if the next token can be a name in a place where a keyword can follow.
    pub(super) fn is_plain_name(&self) -> bool {
        let is_exception =
            matches!(self.peek(), Token::Word(word) if contains(&NOT_AN_ALIAS, word));
        is_name(self.peek()) && !is_exception
    }

    /// Reads a name in a place where a keyword can follow.
    pub(super) fn plain_name(&mut self) -> Result<String> {
        if self.is_plain_name() {
            return self.name();
        }
        Err(self.unexpected("a name"))
    }

    /// Reads the name of a table or an index.
    fn object_name(&mut self) -> Result<String> {
        let name = self.name()?;
        if self.is_symbol(".") {
            return Err(Error::Unsupported("names with a database, such as main.t"));
        }
        Ok(name)
    }

    /// Reads the table that a statement changes.
    fn changed_table(&mut self) -> Result<String> {
        let name = self.object_name()?;
        self.refuse(&["AS"], "aliases for a table that changes")?;
        self.refuse(&["INDEXED", "NOT"], "INDEXED BY")?;
        Ok(name)
    }

    fn alias(&mut self) -> Result<Option<String>> {
        self.refuse_window()?;
        if self.eat_keyword("AS") || self.is_plain_name() {
            return self.name().map(Some);
        }
        Ok(None)
    }

    /// Reads a type, such as `VARCHAR(20)`. Any words can be a type.
    pub(super) fn type_name(&mut self) -> Result<Option<String>> {
        let start = self.at;
        while self.is_plain_name() {
            self.advance();
        }
        if start == self.at {
            return Ok(None);
        }
        if self.eat_symbol("(") {
            let sizes = self.list(|parser| {
                let _ = parser.eat_symbol("-") || parser.eat_symbol("+");
                match parser.peek() {
                    Token::Integer(_) | Token::Literal(Value::Integer(_) | Value::Real(_)) => {
                        parser.advance();
                        Ok(())
                    }
                    _ => Err(parser.unexpected("a number")),
                }
            })?;
            if sizes.len() > 2 {
                return Err(self.unexpected("at most two numbers"));
            }
            self.expect_symbol(")")?;
        }
        let text = self.tokens[start].1.start..self.tokens[self.at - 1].1.end;
        Ok(Some(self.sql[text].to_owned()))
    }
}

/// Statements.
impl Parser<'_> {
    fn statement(&mut self) -> Result<Statement> {
        if !self.eat_keyword("EXPLAIN") {
            return self.command();
        }
        let mode = if self.eat_keyword("QUERY") {
            self.expect_keyword("PLAN")?;
            ExplainMode::QueryPlan
        } else {
            ExplainMode::Bytecode
        };
        let statement = Box::new(self.command()?);
        Ok(Statement::Explain { mode, statement })
    }

    fn command(&mut self) -> Result<Statement> {
        let Token::Word(word) = *self.peek() else {
            return Err(self.unexpected("a statement"));
        };
        match word.to_ascii_uppercase().as_str() {
            "SELECT" => Ok(Statement::Select(Box::new(self.select()?))),
            "INSERT" | "REPLACE" => self.insert().map(Statement::Insert),
            "UPDATE" => self.update().map(Statement::Update),
            "DELETE" => self.delete().map(Statement::Delete),
            "CREATE" => self.create(),
            "DROP" => self.drop_object(),
            "BEGIN" => self.begin(),
            "COMMIT" | "END" => {
                self.advance();
                self.transaction_name()?;
                Ok(Statement::Commit)
            }
            "ROLLBACK" => {
                self.advance();
                self.transaction_name()?;
                self.refuse(&["TO"], "savepoints")?;
                Ok(Statement::Rollback)
            }
            "WITH" => Err(Error::Unsupported("common table expressions")),
            "VALUES" => Err(Error::Unsupported("VALUES outside of INSERT")),
            "ANALYZE" => {
                self.advance();
                if is_name(self.peek()) {
                    return Err(Error::Unsupported("ANALYZE for only one table or index"));
                }
                Ok(Statement::Analyze)
            }
            "ALTER" | "ATTACH" | "DETACH" | "PRAGMA" | "REINDEX" | "RELEASE" | "SAVEPOINT"
            | "VACUUM" => Err(Error::Unsupported("this statement")),
            _ => Err(self.unexpected("a statement")),
        }
    }

    fn select(&mut self) -> Result<Select> {
        self.expect_keyword("SELECT")?;
        let distinct = self.eat_keyword("DISTINCT");
        if !distinct {
            self.eat_keyword("ALL");
        }
        let columns = self.list(Self::result_column)?;
        let from = if self.eat_keyword("FROM") {
            self.table_sources()?
        } else {
            Vec::new()
        };
        let filter = self.optional_expression("WHERE")?;
        let group_by = if self.eat_keyword("GROUP") {
            self.expect_keyword("BY")?;
            self.list(Self::expression)?
        } else {
            Vec::new()
        };
        let having = self.optional_expression("HAVING")?;
        self.refuse_window()?;
        self.refuse(&["UNION", "INTERSECT", "EXCEPT"], "compound queries")?;
        let order_by = if self.eat_keyword("ORDER") {
            self.expect_keyword("BY")?;
            self.list(Self::order_by)?
        } else {
            Vec::new()
        };
        let mut limit = self.optional_expression("LIMIT")?;
        let mut offset = None;
        if limit.is_some() {
            offset = self.optional_expression("OFFSET")?;
            if offset.is_none() && self.eat_symbol(",") {
                // In this form, which comes from MySQL, the offset is the first number.
                offset = limit.replace(self.expression()?);
            }
        }
        Ok(Select {
            distinct,
            columns,
            from,
            filter,
            group_by,
            having,
            order_by,
            limit,
            offset,
        })
    }

    /// Reads an expression if this keyword comes before it.
    fn optional_expression(&mut self, keyword: &str) -> Result<Option<Expr>> {
        if self.eat_keyword(keyword) {
            return self.expression().map(Some);
        }
        Ok(None)
    }

    fn result_column(&mut self) -> Result<ResultColumn> {
        if self.eat_symbol("*") {
            return Ok(ResultColumn::AllColumns);
        }
        if *self.peek_after(1) == Token::Symbol(".") && *self.peek_after(2) == Token::Symbol("*") {
            let table = self.name()?;
            self.expect_symbol(".")?;
            self.expect_symbol("*")?;
            return Ok(ResultColumn::TableColumns(table));
        }
        let expr = self.expression()?;
        let alias = self.alias()?;
        Ok(ResultColumn::Expr { expr, alias })
    }

    fn table_sources(&mut self) -> Result<Vec<FromTable>> {
        let mut tables = vec![self.table_source()?];
        loop {
            self.refuse(
                &["LEFT", "RIGHT", "FULL", "OUTER", "NATURAL"],
                "outer joins and natural joins",
            )?;
            let is_cross = self.eat_keyword("CROSS");
            if is_cross || self.eat_keyword("INNER") {
                // SQLite accepts more combinations, such as `INNER NATURAL JOIN`.
                self.refuse(&NOT_AN_ALIAS, "this kind of join")?;
                self.expect_keyword("JOIN")?;
            } else if !self.eat_symbol(",") && !self.eat_keyword("JOIN") {
                return Ok(tables);
            }
            let mut table = self.table_source()?;
            self.refuse(&["USING"], "USING")?;
            table.is_cross = is_cross;
            table.on = self.optional_expression("ON")?;
            tables.push(table);
        }
    }

    fn table_source(&mut self) -> Result<FromTable> {
        if self.is_symbol("(") {
            return Err(Error::Unsupported("subqueries"));
        }
        let name = self.object_name()?;
        if self.is_symbol("(") {
            return Err(Error::Unsupported("functions that return a table"));
        }
        let alias = self.alias()?;
        self.refuse(&["INDEXED", "NOT"], "INDEXED BY")?;
        Ok(FromTable {
            name,
            alias,
            is_cross: false,
            on: None,
        })
    }

    fn order_by(&mut self) -> Result<OrderBy> {
        let expr = self.expression()?;
        let descending = self.descending();
        let nulls_first = if !self.eat_keyword("NULLS") {
            None
        } else if self.eat_keyword("FIRST") {
            Some(true)
        } else {
            self.expect_keyword("LAST")?;
            Some(false)
        };
        Ok(OrderBy {
            expr,
            descending,
            nulls_first,
        })
    }

    /// Reads `ASC` or `DESC`. Without one of them, the order is ascending.
    fn descending(&mut self) -> bool {
        !self.eat_keyword("ASC") && self.eat_keyword("DESC")
    }

    fn insert(&mut self) -> Result<Insert> {
        let on_conflict = if self.eat_keyword("REPLACE") {
            Some(OnConflict::Replace)
        } else {
            self.expect_keyword("INSERT")?;
            self.on_conflict()?
        };
        self.expect_keyword("INTO")?;
        let table = self.changed_table()?;
        let columns = if self.eat_symbol("(") {
            let columns = self.list(Self::name)?;
            self.expect_symbol(")")?;
            columns
        } else {
            Vec::new()
        };
        let source = if self.eat_keyword("DEFAULT") {
            self.expect_keyword("VALUES")?;
            InsertSource::DefaultValues
        } else if self.eat_keyword("VALUES") {
            let rows = self.list(Self::row)?;
            if rows.iter().any(|row| row.len() != rows[0].len()) {
                return Err(self.error("all rows of VALUES need the same number of values"));
            }
            self.refuse(&["UNION", "INTERSECT", "EXCEPT"], "compound queries")?;
            InsertSource::Values(rows)
        } else if self.is_keyword("SELECT") {
            InsertSource::Select(Box::new(self.select()?))
        } else {
            self.refuse(&["WITH"], "common table expressions")?;
            return Err(self.unexpected("VALUES or SELECT"));
        };
        self.refuse(&["ON"], "ON CONFLICT")?;
        self.refuse(&["RETURNING"], "RETURNING")?;
        Ok(Insert {
            on_conflict,
            table,
            columns,
            source,
        })
    }

    /// Reads one row of `VALUES`.
    fn row(&mut self) -> Result<Vec<Expr>> {
        self.expect_symbol("(")?;
        let values = self.list(Self::expression)?;
        self.expect_symbol(")")?;
        Ok(values)
    }

    /// Reads `OR IGNORE` and similar words after `INSERT` or `UPDATE`.
    fn on_conflict(&mut self) -> Result<Option<OnConflict>> {
        if !self.eat_keyword("OR") {
            return Ok(None);
        }
        let actions = [
            ("ABORT", OnConflict::Abort),
            ("FAIL", OnConflict::Fail),
            ("IGNORE", OnConflict::Ignore),
            ("REPLACE", OnConflict::Replace),
            ("ROLLBACK", OnConflict::Rollback),
        ];
        for (keyword, action) in actions {
            if self.eat_keyword(keyword) {
                return Ok(Some(action));
            }
        }
        Err(self.unexpected("ABORT, FAIL, IGNORE, REPLACE, or ROLLBACK"))
    }

    fn update(&mut self) -> Result<Update> {
        self.expect_keyword("UPDATE")?;
        let on_conflict = self.on_conflict()?;
        let table = self.changed_table()?;
        self.expect_keyword("SET")?;
        let changes = self.list(|parser| {
            if parser.is_symbol("(") {
                return Err(Error::Unsupported("row values"));
            }
            let column = parser.name()?;
            parser.expect_symbol("=")?;
            Ok((column, parser.expression()?))
        })?;
        self.refuse(&["FROM"], "UPDATE with FROM")?;
        let filter = self.optional_expression("WHERE")?;
        self.refuse(&["RETURNING"], "RETURNING")?;
        Ok(Update {
            on_conflict,
            table,
            changes,
            filter,
        })
    }

    fn delete(&mut self) -> Result<Delete> {
        self.expect_keyword("DELETE")?;
        self.expect_keyword("FROM")?;
        let table = self.changed_table()?;
        let filter = self.optional_expression("WHERE")?;
        self.refuse(&["RETURNING"], "RETURNING")?;
        Ok(Delete { table, filter })
    }

    fn begin(&mut self) -> Result<Statement> {
        self.expect_keyword("BEGIN")?;
        let modes = [
            ("DEFERRED", TransactionMode::Deferred),
            ("IMMEDIATE", TransactionMode::Immediate),
            ("EXCLUSIVE", TransactionMode::Exclusive),
            ("CONCURRENT", TransactionMode::Concurrent),
        ];
        let mode = modes
            .into_iter()
            .find(|(keyword, _)| self.eat_keyword(keyword))
            .map_or(TransactionMode::Deferred, |(_, mode)| mode);
        self.transaction_name()?;
        Ok(Statement::Begin(mode))
    }

    /// Reads `TRANSACTION name`. Both words are optional, and SQLite ignores the name.
    fn transaction_name(&mut self) -> Result<()> {
        if self.eat_keyword("TRANSACTION") && is_name(self.peek()) {
            self.name()?;
        }
        Ok(())
    }
}

/// Tables and indexes.
impl Parser<'_> {
    fn create(&mut self) -> Result<Statement> {
        self.expect_keyword("CREATE")?;
        self.refuse(&["TEMP", "TEMPORARY"], "temporary tables")?;
        self.refuse(&["VIEW", "TRIGGER", "VIRTUAL"], "this kind of object")?;
        if self.eat_keyword("TABLE") {
            return self.create_table().map(Statement::CreateTable);
        }
        let unique = self.eat_keyword("UNIQUE");
        if !self.eat_keyword("INDEX") {
            return Err(self.unexpected("TABLE or INDEX"));
        }
        let if_not_exists = self.if_not_exists()?;
        let start = self.tokens[self.at].1.start;
        let name = self.object_name()?;
        self.expect_keyword("ON")?;
        let table = self.name()?;
        let columns = self.indexed_columns()?;
        self.refuse(&["WHERE"], "indexes with WHERE")?;
        // SQLite also keeps the spaces and comments before the semicolon.
        let end = self.tokens[self.at].1.start;
        let kind = if unique { "UNIQUE INDEX" } else { "INDEX" };
        Ok(Statement::CreateIndex(CreateIndex {
            unique,
            if_not_exists,
            name,
            table,
            columns,
            text: format!("CREATE {kind} {}", &self.sql[start..end]),
        }))
    }

    fn if_not_exists(&mut self) -> Result<bool> {
        let found = self.eat_keyword("IF");
        if found {
            self.expect_keyword("NOT")?;
            self.expect_keyword("EXISTS")?;
        }
        Ok(found)
    }

    fn drop_object(&mut self) -> Result<Statement> {
        self.expect_keyword("DROP")?;
        self.refuse(&["VIEW", "TRIGGER"], "this kind of object")?;
        let is_table = self.eat_keyword("TABLE");
        if !is_table && !self.eat_keyword("INDEX") {
            return Err(self.unexpected("TABLE or INDEX"));
        }
        let if_exists = self.eat_keyword("IF");
        if if_exists {
            self.expect_keyword("EXISTS")?;
        }
        let name = self.object_name()?;
        Ok(if is_table {
            Statement::DropTable { name, if_exists }
        } else {
            Statement::DropIndex { name, if_exists }
        })
    }

    fn create_table(&mut self) -> Result<CreateTable> {
        let if_not_exists = self.if_not_exists()?;
        let start = self.tokens[self.at].1.start;
        let name = self.object_name()?;
        self.refuse(&["AS"], "CREATE TABLE with AS")?;
        self.expect_symbol("(")?;
        let mut columns = vec![self.column_def()?];
        let mut constraints = Vec::new();
        while self.eat_symbol(",") {
            if self.is_table_constraint() {
                // Columns cannot follow after this.
                constraints = self.table_constraints()?;
                break;
            }
            columns.push(self.column_def()?);
        }
        self.expect_symbol(")")?;
        let mut table = CreateTable {
            if_not_exists,
            name,
            columns,
            constraints,
            without_rowid: false,
            strict: false,
            text: String::new(),
        };
        // SQLite accepts a comma even before the first option.
        let mut has_option =
            self.eat_symbol(",") || self.is_keyword("WITHOUT") || self.is_keyword("STRICT");
        while has_option {
            if self.eat_keyword("WITHOUT") {
                self.expect_keyword("ROWID")?;
                table.without_rowid = true;
            } else {
                self.expect_keyword("STRICT")?;
                table.strict = true;
            }
            has_option = self.eat_symbol(",");
        }
        // After an option, SQLite also keeps the spaces and comments before the semicolon.
        let end = if table.strict || table.without_rowid {
            self.tokens[self.at].1.start
        } else {
            self.tokens[self.at - 1].1.end
        };
        table.text = format!("CREATE TABLE {}", &self.sql[start..end]);
        Ok(table)
    }

    fn column_def(&mut self) -> Result<ColumnDef> {
        let name = self.name()?;
        let start = self.at;
        let mut type_name = self.type_name()?;
        // Without an expression after them, SQLite ignores the words GENERATED ALWAYS.
        let text_of = |token: usize| &self.sql[self.tokens[token].1.clone()];
        if self.at >= start + 2
            && text_of(self.at - 2).eq_ignore_ascii_case("GENERATED")
            && text_of(self.at - 1).eq_ignore_ascii_case("ALWAYS")
        {
            let text = self.tokens[start].1.start..self.tokens[self.at - 3].1.end;
            type_name = (self.at > start + 2).then(|| self.sql[text].to_owned());
        }
        let mut constraints = Vec::new();
        loop {
            if self.eat_keyword("CONSTRAINT") {
                self.name()?;
            } else if self.eat_keyword("NULL") {
                // This word has no effect.
            } else if let Some(constraint) = self.column_constraint()? {
                constraints.push(constraint);
            } else {
                return Ok(ColumnDef {
                    name,
                    type_name,
                    constraints,
                });
            }
            self.refuse(&["ON"], "ON CONFLICT")?;
        }
    }

    fn column_constraint(&mut self) -> Result<Option<ColumnConstraint>> {
        self.refuse(&["REFERENCES", "DEFERRABLE"], "foreign keys")?;
        self.refuse(&["AS"], "generated columns")?;
        Ok(Some(if self.eat_keyword("PRIMARY") {
            self.expect_keyword("KEY")?;
            let descending = self.descending();
            self.refuse(&["ON"], "ON CONFLICT")?;
            ColumnConstraint::PrimaryKey {
                descending,
                autoincrement: self.eat_keyword("AUTOINCREMENT"),
            }
        } else if self.eat_keyword("NOT") {
            self.refuse(&["DEFERRABLE"], "foreign keys")?;
            self.expect_keyword("NULL")?;
            ColumnConstraint::NotNull
        } else if self.eat_keyword("UNIQUE") {
            ColumnConstraint::Unique
        } else if self.eat_keyword("CHECK") {
            ColumnConstraint::Check(self.in_parentheses()?)
        } else if self.eat_keyword("DEFAULT") {
            ColumnConstraint::Default(self.default_value()?)
        } else if self.eat_keyword("COLLATE") {
            ColumnConstraint::Collate(self.plain_name()?)
        } else {
            return Ok(None);
        }))
    }

    fn is_table_constraint(&self) -> bool {
        ["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"]
            .iter()
            .any(|keyword| self.is_keyword(keyword))
    }

    /// Reads one or more constraints. In SQLite, the commas between them are optional.
    fn table_constraints(&mut self) -> Result<Vec<TableConstraint>> {
        let mut constraints = Vec::new();
        loop {
            if self.eat_keyword("CONSTRAINT") {
                // SQLite accepts a name without a constraint, so this is a complete item.
                self.name()?;
            } else {
                constraints.push(self.table_constraint()?);
            }
            let has_comma = self.eat_symbol(",");
            if !has_comma && !self.is_table_constraint() {
                return Ok(constraints);
            }
        }
    }

    fn table_constraint(&mut self) -> Result<TableConstraint> {
        self.refuse(&["FOREIGN"], "foreign keys")?;
        let constraint = if self.eat_keyword("PRIMARY") {
            self.expect_keyword("KEY")?;
            self.expect_symbol("(")?;
            let columns = self.list(Self::indexed_column)?;
            let autoincrement = self.eat_keyword("AUTOINCREMENT");
            self.expect_symbol(")")?;
            TableConstraint::PrimaryKey {
                columns,
                autoincrement,
            }
        } else if self.eat_keyword("UNIQUE") {
            TableConstraint::Unique(self.indexed_columns()?)
        } else if self.eat_keyword("CHECK") {
            TableConstraint::Check(self.in_parentheses()?)
        } else {
            return Err(self.unexpected("a constraint"));
        };
        self.refuse(&["ON"], "ON CONFLICT")?;
        Ok(constraint)
    }

    fn indexed_columns(&mut self) -> Result<Vec<IndexedColumn>> {
        self.expect_symbol("(")?;
        let columns = self.list(Self::indexed_column)?;
        self.expect_symbol(")")?;
        Ok(columns)
    }

    fn indexed_column(&mut self) -> Result<IndexedColumn> {
        let (column, collation) = match self.expression()? {
            Expr::Collate { value, collation } => (*value, Some(collation)),
            column => (column, None),
        };
        // SQLite also accepts a name in single quotes here.
        let (Expr::Column { table: None, name } | Expr::Literal(Value::Text(name))) = column else {
            return Err(Error::Unsupported("indexes on expressions"));
        };
        Ok(IndexedColumn {
            name,
            collation,
            descending: self.descending(),
        })
    }
}
