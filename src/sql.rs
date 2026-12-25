//! SQL text, and the tree that it describes.
//!
//! ```text
//! "1 + 2 * 3"   --lexer-->   1  +  2  *  3   --parser-->      +
//!                                                            / \
//!                                                           1   *
//!                                                              / \
//!                                                             2   3
//! ```
//!
//! The parser only looks at the structure. It does not know which tables exist.

pub mod ast;
mod expression;
mod lexer;
mod parser;
mod print;

pub use parser::parse;

/// Words that can never be a name without quotes.
///
/// SQL has many more keywords. SQLite accepts the others as names where that is clear.
const RESERVED: [&str; 58] = [
    "ADD",
    "ALL",
    "ALTER",
    "AND",
    "AS",
    "AUTOINCREMENT",
    "BETWEEN",
    "CASE",
    "CHECK",
    "COLLATE",
    "COMMIT",
    "CONSTRAINT",
    "CREATE",
    "DEFAULT",
    "DEFERRABLE",
    "DELETE",
    "DISTINCT",
    "DROP",
    "ELSE",
    "ESCAPE",
    "EXCEPT",
    "EXISTS",
    "FOREIGN",
    "FROM",
    "GROUP",
    "HAVING",
    "IN",
    "INDEX",
    "INSERT",
    "INTERSECT",
    "INTO",
    "IS",
    "ISNULL",
    "JOIN",
    "LIMIT",
    "NOT",
    "NOTHING",
    "NOTNULL",
    "NULL",
    "ON",
    "OR",
    "ORDER",
    "PRIMARY",
    "REFERENCES",
    "RETURNING",
    "SELECT",
    "SET",
    "TABLE",
    "THEN",
    "TO",
    "TRANSACTION",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USING",
    "VALUES",
    "WHEN",
    "WHERE",
];

/// Words that can be a name, but not an alias without `AS`. Otherwise `t LEFT JOIN u`
/// would give the table `t` the alias `LEFT`.
const NOT_AN_ALIAS: [&str; 8] = [
    "CROSS", "FULL", "INDEXED", "INNER", "LEFT", "NATURAL", "OUTER", "RIGHT",
];

/// Words that can be a name, but that mean something else in some of the places for names.
const AMBIGUOUS: [&str; 9] = [
    "CAST",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "FALSE",
    "IF",
    "RAISE",
    "TRUE",
    "WITH",
];

/// Returns true if the list has this word, in upper or lower case.
fn contains(words: &[&str], word: &str) -> bool {
    words.iter().any(|known| known.eq_ignore_ascii_case(word))
}
