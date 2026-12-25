//! Pratt parsing: one loop that compares the strength of operators.

use super::ast::{Arguments, BinaryOp, Expr, LikeOp, UnaryOp};
use super::lexer::Token;
use super::parser::{Parser, is_name};
use super::{RESERVED, contains};
use crate::{Error, Result, Value};

/// How many expressions can be inside each other.
///
/// The parser calls itself for each level, and so does all code that visits the tree. Without
/// a limit, a long text could use up the stack, and that ends the whole program. SQLite allows
/// 1000 levels, because its parser keeps its own stack on the heap. Turso allows 100, like us.
const MAX_DEPTH: usize = 100;

/// How strongly an operator holds its operands. A larger number wins.
type Strength = u8;

const OR: Strength = 1;
const AND: Strength = 2;
const NOT: Strength = 3;
const EQUAL: Strength = 4;
const COMPARE: Strength = 5;
const BITS: Strength = 6;
const ADD: Strength = 7;
const MULTIPLY: Strength = 8;
const CONCAT: Strength = 9;
const COLLATE: Strength = 10;
const SIGN: Strength = 11;

const CURRENT_TIMES: [&str; 3] = ["CURRENT_DATE", "CURRENT_TIME", "CURRENT_TIMESTAMP"];

/// Something that can follow a complete operand.
#[derive(Clone, Copy)]
enum Infix {
    Binary(BinaryOp),
    Is,
    IsNull,
    NotNull,
    Like(LikeOp),
    Between,
    In,
    /// `NOT` before `LIKE`, `BETWEEN`, `IN`, or `NULL`.
    Not,
    Collate,
}

impl Infix {
    fn strength(self) -> Strength {
        match self {
            Self::Binary(op) => match op {
                BinaryOp::Or => OR,
                BinaryOp::And => AND,
                BinaryOp::Equal | BinaryOp::NotEqual | BinaryOp::Is | BinaryOp::IsNot => EQUAL,
                BinaryOp::Less
                | BinaryOp::LessOrEqual
                | BinaryOp::Greater
                | BinaryOp::GreaterOrEqual => COMPARE,
                BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::ShiftLeft | BinaryOp::ShiftRight => {
                    BITS
                }
                BinaryOp::Add | BinaryOp::Subtract => ADD,
                BinaryOp::Multiply | BinaryOp::Divide | BinaryOp::Remainder => MULTIPLY,
                BinaryOp::Concat => CONCAT,
            },
            Self::Is
            | Self::IsNull
            | Self::NotNull
            | Self::Like(_)
            | Self::Between
            | Self::In
            | Self::Not => EQUAL,
            Self::Collate => COLLATE,
        }
    }
}

impl Parser<'_> {
    /// Reads a complete expression.
    pub(super) fn expression(&mut self) -> Result<Expr> {
        self.operators(OR)
    }

    /// Reads an operand, and then all operators that are at least as strong as `weakest`.
    ///
    /// A weaker operator stays for the caller, which then uses the result as its left side.
    fn operators(&mut self, weakest: Strength) -> Result<Expr> {
        self.depth += 1;
        Self::check_size(self.depth)?;
        // From here on, `height` is about this expression. The outer one gets its value back.
        let outer_height = std::mem::take(&mut self.height);

        let mut left = self.operand()?;
        self.height += 1;
        while let Some(infix) = self.peek_infix()?
            && infix.strength() >= weakest
        {
            left = self.infix(left, infix)?;
            // The new node is above `left`, so a long chain is also a tall tree.
            self.height += 1;
            Self::check_size(self.height)?;
        }

        self.height = self.height.max(outer_height);
        self.depth -= 1;
        Ok(left)
    }

    /// Reads the right side of an operator. In `a - b - c`, the second minus does not belong
    /// to it, so only stronger operators do.
    fn right_side(&mut self, strength: Strength) -> Result<Box<Expr>> {
        self.operators(strength + 1).map(Box::new)
    }

    fn check_size(size: usize) -> Result<()> {
        if size > MAX_DEPTH {
            return Err(Error::Unsupported("expressions with more than 100 levels"));
        }
        Ok(())
    }

    /// Returns the operator that comes next, and does not move past it.
    fn peek_infix(&self) -> Result<Option<Infix>> {
        Ok(Some(match self.peek() {
            Token::Symbol(symbol) => Infix::Binary(match *symbol {
                "=" | "==" => BinaryOp::Equal,
                "<>" | "!=" => BinaryOp::NotEqual,
                "<" => BinaryOp::Less,
                "<=" => BinaryOp::LessOrEqual,
                ">" => BinaryOp::Greater,
                ">=" => BinaryOp::GreaterOrEqual,
                "&" => BinaryOp::BitAnd,
                "|" => BinaryOp::BitOr,
                "<<" => BinaryOp::ShiftLeft,
                ">>" => BinaryOp::ShiftRight,
                "+" => BinaryOp::Add,
                "-" => BinaryOp::Subtract,
                "*" => BinaryOp::Multiply,
                "/" => BinaryOp::Divide,
                "%" => BinaryOp::Remainder,
                "||" => BinaryOp::Concat,
                "->" => return Err(Error::Unsupported("JSON operators")),
                _ => return Ok(None),
            }),
            Token::Word(word) => match word.to_ascii_uppercase().as_str() {
                "OR" => Infix::Binary(BinaryOp::Or),
                "AND" => Infix::Binary(BinaryOp::And),
                "IS" => Infix::Is,
                "ISNULL" => Infix::IsNull,
                "NOTNULL" => Infix::NotNull,
                "LIKE" => Infix::Like(LikeOp::Like),
                "GLOB" => Infix::Like(LikeOp::Glob),
                "BETWEEN" => Infix::Between,
                "IN" => Infix::In,
                "NOT" => Infix::Not,
                "COLLATE" => Infix::Collate,
                "REGEXP" | "MATCH" => return Err(Error::Unsupported("REGEXP and MATCH")),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        }))
    }

    /// Reads one operator with everything on its right side.
    fn infix(&mut self, left: Expr, infix: Infix) -> Result<Expr> {
        self.advance();
        let left = Box::new(left);
        // Each kind has its own function, because the parser calls itself: a single large
        // function would need room on the stack for the variables of all kinds at every level.
        match infix {
            Infix::Binary(op) => self.binary(left, op),
            Infix::Is => self.is(left),
            Infix::IsNull => Ok(null_test(BinaryOp::Is, left)),
            Infix::NotNull => Ok(null_test(BinaryOp::IsNot, left)),
            Infix::Like(op) => self.like(left, op),
            Infix::Between => self.between(left),
            Infix::In => self.in_list(left),
            Infix::Not => self.negated(left),
            Infix::Collate => Ok(Expr::Collate {
                value: left,
                collation: self.plain_name()?,
            }),
        }
    }

    fn binary(&mut self, left: Box<Expr>, op: BinaryOp) -> Result<Expr> {
        let right = self.right_side(Infix::Binary(op).strength())?;
        Ok(Expr::Binary { op, left, right })
    }

    fn is(&mut self, left: Box<Expr>) -> Result<Expr> {
        let mut is_same = !self.eat_keyword("NOT");
        if self.eat_keyword("DISTINCT") {
            self.expect_keyword("FROM")?;
            // `a IS DISTINCT FROM b` is the long way to say `a IS NOT b`.
            is_same = !is_same;
        }
        self.binary(
            left,
            if is_same {
                BinaryOp::Is
            } else {
                BinaryOp::IsNot
            },
        )
    }

    fn like(&mut self, value: Box<Expr>, op: LikeOp) -> Result<Expr> {
        let pattern = self.right_side(EQUAL)?;
        let escape = if self.eat_keyword("ESCAPE") {
            Some(self.right_side(EQUAL)?)
        } else {
            None
        };
        Ok(Expr::Like {
            op,
            value,
            pattern,
            escape,
        })
    }

    fn between(&mut self, value: Box<Expr>) -> Result<Expr> {
        // The first AND after BETWEEN belongs to it, so `low` stops before an AND.
        let low = self.right_side(AND)?;
        self.expect_keyword("AND")?;
        let high = self.right_side(EQUAL)?;
        Ok(Expr::Between { value, low, high })
    }

    fn in_list(&mut self, value: Box<Expr>) -> Result<Expr> {
        if is_name(self.peek()) {
            return Err(Error::Unsupported("IN with the name of a table"));
        }
        self.expect_symbol("(")?;
        let list = if self.is_symbol(")") {
            Vec::new()
        } else {
            self.values()?
        };
        self.expect_symbol(")")?;
        Ok(Expr::In { value, list })
    }

    /// Reads the operator after `value NOT`.
    fn negated(&mut self, value: Box<Expr>) -> Result<Expr> {
        if self.eat_keyword("NULL") {
            return Ok(null_test(BinaryOp::IsNot, value));
        }
        let next = self.peek_infix()?;
        if !matches!(next, Some(Infix::Like(_) | Infix::Between | Infix::In)) {
            return Err(self.unexpected("LIKE, GLOB, BETWEEN, IN, or NULL"));
        }
        self.advance();
        let positive = match next {
            Some(Infix::Like(op)) => self.like(value, op),
            Some(Infix::Between) => self.between(value),
            _ => self.in_list(value),
        }?;
        self.height += 1;
        Ok(Expr::Unary {
            op: UnaryOp::Not,
            operand: Box::new(positive),
        })
    }

    /// Reads the part of an expression that starts without a left side.
    fn operand(&mut self) -> Result<Expr> {
        for (symbol, op) in [
            ("-", UnaryOp::Negate),
            ("+", UnaryOp::Plus),
            ("~", UnaryOp::BitNot),
        ] {
            if self.eat_symbol(symbol) {
                return self.unary(op, SIGN);
            }
        }
        if self.is_symbol("(") {
            return self.in_parentheses();
        }
        let before_parenthesis = *self.peek_after(1) == Token::Symbol("(");
        let before_dot = *self.peek_after(1) == Token::Symbol(".");
        // In 'a'.b, the text is the name of a table.
        if !(before_dot && matches!(self.peek(), Token::String(_)))
            && let Some(value) = self.literal()
        {
            return Ok(Expr::Literal(value));
        }
        let Token::Word(word) = *self.peek() else {
            return match self.peek() {
                Token::QuotedName(_) | Token::String(_) => self.column_or_call(),
                _ => Err(self.unexpected("a value")),
            };
        };
        match word.to_ascii_uppercase().as_str() {
            "NOT" => {
                self.advance();
                self.unary(UnaryOp::Not, NOT)
            }
            "CASE" => self.case(),
            "CAST" if before_parenthesis => self.cast(),
            // SQLite reads these two as names in other places, but not here.
            "CAST" | "RAISE" => Err(self.unexpected("a value")),
            "EXISTS" => Err(Error::Unsupported("subqueries")),
            _ if contains(&CURRENT_TIMES, word) => {
                Err(Error::Unsupported("the current date and time"))
            }
            "TRUE" | "FALSE" if !before_parenthesis && !before_dot => {
                self.advance();
                Ok(Expr::Boolean(word.eq_ignore_ascii_case("TRUE")))
            }
            _ if contains(&RESERVED, word) => Err(self.unexpected("a value")),
            _ => self.column_or_call(),
        }
    }

    /// Reads the operand of an operator that is already behind us.
    fn unary(&mut self, op: UnaryOp, strength: Strength) -> Result<Expr> {
        if let Some(smallest) = self.smallest_integer(op) {
            return Ok(smallest);
        }
        let operand = Box::new(self.operators(strength)?);
        Ok(Expr::Unary { op, operand })
    }

    /// Without its minus, 9223372036854775808 is too large for an integer.
    fn smallest_integer(&mut self, op: UnaryOp) -> Option<Expr> {
        if op != UnaryOp::Negate || *self.peek() != Token::Integer(1 << 63) {
            return None;
        }
        self.advance();
        Some(Expr::Literal(Value::Integer(i64::MIN)))
    }

    /// Reads a fixed value, if there is one.
    fn literal(&mut self) -> Option<Value> {
        if !is_literal(self.peek()) {
            return None;
        }
        Some(match self.advance() {
            Token::String(text) => Value::Text(text),
            Token::Literal(value) => value,
            // Only `i64::MAX + 1` does not fit. Like all larger integers, it becomes a real.
            Token::Integer(number) => i64::try_from(number)
                .map_or(Value::Real(9_223_372_036_854_775_808.0), Value::Integer),
            _ => Value::Null,
        })
    }

    fn column_or_call(&mut self) -> Result<Expr> {
        let name = self.name()?;
        if self.eat_symbol("(") {
            return self.call(name);
        }
        if !self.eat_symbol(".") {
            return Ok(Expr::Column { table: None, name });
        }
        let table = Some(name);
        let name = self.name()?;
        if self.is_symbol(".") {
            return Err(Error::Unsupported("names with a database, such as main.t"));
        }
        Ok(Expr::Column { table, name })
    }

    /// Reads the arguments of a function, after the opening parenthesis.
    fn call(&mut self, name: String) -> Result<Expr> {
        let args = if self.eat_symbol("*") {
            Arguments::Star
        } else {
            let distinct = self.eat_keyword("DISTINCT");
            if !distinct {
                self.eat_keyword("ALL");
            }
            let values = if self.is_symbol(")") {
                Vec::new()
            } else {
                self.values()?
            };
            self.refuse(&["ORDER"], "ORDER BY inside a function")?;
            Arguments::List { distinct, values }
        };
        self.expect_symbol(")")?;
        // These two words are also valid names, and `count(*) over` gives the alias `over`.
        let before_parenthesis = *self.peek_after(1) == Token::Symbol("(");
        let has_filter = self.is_keyword("FILTER") && before_parenthesis;
        let has_window =
            self.is_keyword("OVER") && (before_parenthesis || is_name(self.peek_after(1)));
        if has_filter || has_window {
            return Err(Error::Unsupported("FILTER and window functions"));
        }
        Ok(Expr::Call { name, args })
    }

    fn case(&mut self) -> Result<Expr> {
        self.expect_keyword("CASE")?;
        let operand = if self.is_keyword("WHEN") {
            None
        } else {
            Some(Box::new(self.expression()?))
        };
        let mut branches = Vec::new();
        while branches.is_empty() || self.is_keyword("WHEN") {
            self.expect_keyword("WHEN")?;
            let when = self.expression()?;
            self.expect_keyword("THEN")?;
            branches.push((when, self.expression()?));
        }
        let otherwise = if self.eat_keyword("ELSE") {
            Some(Box::new(self.expression()?))
        } else {
            None
        };
        self.expect_keyword("END")?;
        Ok(Expr::Case {
            operand,
            branches,
            otherwise,
        })
    }

    fn cast(&mut self) -> Result<Expr> {
        self.expect_keyword("CAST")?;
        self.expect_symbol("(")?;
        let value = Box::new(self.expression()?);
        self.expect_keyword("AS")?;
        let type_name = self.type_name()?.unwrap_or_default();
        self.expect_symbol(")")?;
        Ok(Expr::Cast { value, type_name })
    }

    /// Reads one or more expressions with a comma between them.
    fn values(&mut self) -> Result<Vec<Expr>> {
        self.refuse(&["SELECT", "WITH", "VALUES"], "subqueries")?;
        self.list(Self::expression)
    }

    pub(super) fn in_parentheses(&mut self) -> Result<Expr> {
        self.expect_symbol("(")?;
        self.refuse(&["SELECT", "WITH", "VALUES"], "subqueries")?;
        let expr = self.expression()?;
        if self.is_symbol(",") {
            return Err(Error::Unsupported("row values"));
        }
        self.expect_symbol(")")?;
        Ok(expr)
    }

    /// Reads the value after `DEFAULT`. Without parentheses, it cannot have operators.
    pub(super) fn default_value(&mut self) -> Result<Expr> {
        if self.is_symbol("(") {
            return self.in_parentheses();
        }
        let sign = if self.eat_symbol("-") {
            Some(UnaryOp::Negate)
        } else if self.eat_symbol("+") {
            Some(UnaryOp::Plus)
        } else {
            None
        };
        self.refuse(&CURRENT_TIMES, "the current date and time")?;
        if let Some(op) = sign {
            if let Some(smallest) = self.smallest_integer(op) {
                return Ok(smallest);
            }
            let value = self.literal().ok_or_else(|| self.unexpected("a number"))?;
            let operand = Box::new(Expr::Literal(value));
            return Ok(Expr::Unary { op, operand });
        }
        if let Some(value) = self.literal() {
            return Ok(Expr::Literal(value));
        }
        if self.eat_keyword("TRUE") {
            return Ok(Expr::Boolean(true));
        }
        if self.eat_keyword("FALSE") {
            return Ok(Expr::Boolean(false));
        }
        // SQLite reads a name as a text here.
        if self.is_plain_name() || self.is_keyword("INDEXED") {
            return Ok(Expr::Literal(Value::Text(self.name()?)));
        }
        Err(self.unexpected("a fixed value"))
    }
}

fn is_literal(token: &Token<'_>) -> bool {
    match token {
        Token::Integer(_) | Token::Literal(_) | Token::String(_) => true,
        Token::Word(word) => word.eq_ignore_ascii_case("NULL"),
        _ => false,
    }
}

fn null_test(op: BinaryOp, value: Box<Expr>) -> Expr {
    Expr::Binary {
        op,
        left: value,
        right: Box::new(Expr::Literal(Value::Null)),
    }
}
