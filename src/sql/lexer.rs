//! Splits SQL text into tokens.

use std::ops::Range;

use crate::{Error, Result, Value};

/// The smallest part of SQL that has a meaning.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Token<'sql> {
    /// A keyword or a name. Only the parser knows which one.
    Word(&'sql str),
    /// A name in quotes, which is never a keyword: `"a"`, `[a]`, or `` `a` ``.
    QuotedName(String),
    /// A text in single quotes.
    String(String),
    /// A decimal integer. The largest one is `i64::MAX + 1`, because
    /// -9223372036854775808 is a valid `i64` and the minus is a token of its own.
    Integer(u64),
    /// A real number, a blob, or a hexadecimal integer.
    Literal(Value),
    /// An operator or a punctuation mark.
    Symbol(&'static str),
    /// The end of the text.
    End,
}

/// The longer symbols come first, so that `<=` is not read as `<` and `=`.
const SYMBOLS: [&str; 25] = [
    "->", "||", "<<", ">>", "<=", ">=", "<>", "==", "!=", "(", ")", ",", ";", ".", "*", "+", "-",
    "/", "%", "=", "<", ">", "&", "|", "~",
];

/// Returns all tokens with their place in the text. The last one is [`Token::End`].
pub(super) fn tokenize(sql: &str) -> Result<Vec<(Token<'_>, Range<usize>)>> {
    let mut lexer = Lexer { sql, at: 0 };
    let mut tokens = Vec::new();
    loop {
        lexer.skip_space();
        let start = lexer.at;
        let token = lexer.token()?;
        let is_end = token == Token::End;
        tokens.push((token, start..lexer.at));
        if is_end {
            return Ok(tokens);
        }
    }
}

struct Lexer<'sql> {
    sql: &'sql str,
    at: usize,
}

impl<'sql> Lexer<'sql> {
    fn rest(&self) -> &'sql str {
        &self.sql[self.at..]
    }

    /// Moves past all bytes for which `test` is true, and returns them.
    fn take_while(&mut self, test: impl Fn(u8) -> bool) -> &'sql str {
        let rest = self.rest();
        let len = rest.bytes().take_while(|&byte| test(byte)).count();
        self.at += len;
        &rest[..len]
    }

    /// Skips white space and comments.
    fn skip_space(&mut self) {
        loop {
            let rest = self.rest();
            self.at += if rest.starts_with([' ', '\t', '\n', '\r', '\x0c', '\u{feff}']) {
                rest.chars().next().map_or(0, char::len_utf8)
            } else if rest.starts_with("--") {
                rest.find('\n').unwrap_or(rest.len())
            } else if rest.starts_with("/*") && rest.len() > 2 {
                // SQLite also accepts a comment without an end.
                rest[2..].find("*/").map_or(rest.len(), |end| end + 4)
            } else {
                return;
            };
        }
    }

    fn token(&mut self) -> Result<Token<'sql>> {
        let rest = self.rest();
        let next_is_digit = rest.as_bytes().get(1).is_some_and(u8::is_ascii_digit);
        match rest.bytes().next() {
            None => Ok(Token::End),
            Some(b'\'') => self.quoted('\'').map(Token::String),
            Some(b'"') => self.quoted('"').map(Token::QuotedName),
            Some(b'`') => self.quoted('`').map(Token::QuotedName),
            Some(b'[') => {
                let end = rest
                    .find(']')
                    .ok_or_else(|| self.error("no ] after this"))?;
                self.at += end + 1;
                Ok(Token::QuotedName(rest[1..end].to_owned()))
            }
            Some(b'0'..=b'9') => self.number(),
            Some(b'.') if next_is_digit => self.number(),
            Some(b'x' | b'X') if rest[1..].starts_with('\'') => self.blob(),
            Some(byte) if is_word_byte(byte) && byte != b'$' => {
                Ok(Token::Word(self.take_while(is_word_byte)))
            }
            Some(b'?' | b':' | b'@' | b'$') => Err(Error::Unsupported("parameters")),
            Some(_) => {
                let symbol = SYMBOLS.iter().find(|symbol| rest.starts_with(**symbol));
                let symbol = symbol.ok_or_else(|| self.error("this character has no meaning"))?;
                self.at += symbol.len();
                Ok(Token::Symbol(symbol))
            }
        }
    }

    /// Reads a text in quotes. Inside it, two quotes stand for one.
    fn quoted(&mut self, quote: char) -> Result<String> {
        let mut text = String::new();
        let mut rest = &self.rest()[1..];
        loop {
            let (part, after) = rest
                .split_once(quote)
                .ok_or_else(|| self.error("this quote has no end"))?;
            text.push_str(part);
            let Some(after_second) = after.strip_prefix(quote) else {
                self.at = self.sql.len() - after.len();
                return Ok(text);
            };
            text.push(quote);
            rest = after_second;
        }
    }

    /// Reads a blob, such as `x'00ff'`.
    fn blob(&mut self) -> Result<Token<'sql>> {
        let bad_blob = self.error("a blob needs pairs of hex digits");
        let Some((digits, after)) = self.rest()[2..].split_once('\'') else {
            return Err(bad_blob);
        };
        let digits: Option<Vec<u8>> = digits.bytes().map(hex_digit).collect();
        let Some(digits) = digits.filter(|digits| digits.len().is_multiple_of(2)) else {
            return Err(bad_blob);
        };
        self.at = self.sql.len() - after.len();
        let bytes = digits.chunks(2).map(|pair| pair[0] << 4 | pair[1]);
        Ok(Token::Literal(Value::Blob(bytes.collect())))
    }

    fn number(&mut self) -> Result<Token<'sql>> {
        let bad_number = self.error("this is not a number");
        let start = self.at;
        let is_digit = |byte: u8| byte.is_ascii_digit() || byte == b'_';

        let rest = self.rest();
        let is_hex = rest.starts_with("0x") || rest.starts_with("0X");
        let mut is_real = false;
        if is_hex {
            self.at += 2;
            self.take_while(|byte| byte.is_ascii_hexdigit() || byte == b'_');
        } else {
            self.take_while(is_digit);
            if self.rest().starts_with('.') {
                is_real = true;
                self.at += 1;
                self.take_while(is_digit);
            }
            if let Some(exponent) = self.rest().strip_prefix(['e', 'E']) {
                let digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
                is_real = true;
                self.at = self.sql.len() - digits.len();
                self.take_while(is_digit);
            }
        }
        // `12abc` is one wrong token, and not the number 12 with the alias `abc`.
        if !self.take_while(is_word_byte).is_empty() {
            return Err(bad_number);
        }

        let text = &self.sql[start..self.at];
        let Some(digits) = without_separators(text, is_hex) else {
            return Err(bad_number);
        };
        if is_hex {
            let digits = digits[2..].trim_start_matches('0');
            if digits.is_empty() && text.len() > 2 {
                return Ok(Token::Literal(Value::Integer(0)));
            }
            let bits = u64::from_str_radix(digits, 16).map_err(|_| bad_number)?;
            // Hexadecimal numbers describe the 64 bits, so the first bit is the sign.
            return Ok(Token::Literal(Value::Integer(bits.cast_signed())));
        }
        match digits.parse() {
            Ok(number) if !is_real && number <= 1 << 63 => Ok(Token::Integer(number)),
            // An integer that is too large becomes a real number.
            _ => digits
                .parse()
                .map(|number| Token::Literal(Value::Real(number)))
                .map_err(|_| bad_number),
        }
    }

    fn error(&self, message: &str) -> Error {
        Error::syntax(message, self.at)
    }
}

/// Removes the separators from a number such as `1_000`. Each one must be between digits.
fn without_separators(text: &str, is_hex: bool) -> Option<String> {
    let is_digit = |byte: Option<&u8>| {
        byte.is_some_and(|byte| {
            if is_hex {
                byte.is_ascii_hexdigit()
            } else {
                byte.is_ascii_digit()
            }
        })
    };
    let bytes = text.as_bytes();
    let is_valid = (0..bytes.len())
        .filter(|&i| bytes[i] == b'_')
        .all(|i| is_digit(bytes[..i].last()) && is_digit(bytes.get(i + 1)));
    is_valid.then(|| text.replace('_', ""))
}

fn hex_digit(byte: u8) -> Option<u8> {
    let digit = char::from(byte).to_digit(16)?;
    u8::try_from(digit).ok()
}

/// Returns true for the bytes of a name. All characters outside of ASCII count as letters.
pub(super) fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || !byte.is_ascii()
}
