//! The interactive shell of the `literust` program.

use std::io::{BufRead, Write};
use std::path::Path;

use literust::schema::ObjectKind;
use literust::sql::ast::{ExplainMode, Statement};
use literust::{Database, Rows, Value, sql};

use crate::{CliResult, with_marked_line};

const HELP: &str = "\
Write SQL and end it with a semicolon. EXPLAIN shows its program, and EXPLAIN QUERY PLAN shows
how it finds the rows.
  .checkpoint       Move the changes from the -wal file into the database
  .headers on|off   Show the names of the columns
  .help             Show this text
  .quit             Leave the shell
  .schema           Show the CREATE statements
  .stats on|off     Show how many pages each statement reads
  .tables           List the tables
";

/// Whether a person sees the output while they write the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// Show a prompt. An error only concerns the person who sees it.
    Terminal,
    /// Show no prompt. If a statement fails, the program must fail too.
    Pipe,
}

/// Reads statements until the input ends, and writes their rows.
pub fn run(path: &Path, mut lines: impl BufRead, out: &mut impl Write, input: Input) -> CliResult {
    let mut shell = Shell {
        path,
        db: None,
        out,
        show_headers: false,
        show_stats: false,
        failed: 0,
    };
    if input == Input::Terminal {
        writeln!(shell.out, "Write .help for help, and .quit to leave.")?;
    }
    // The start of a statement that has no end yet.
    let mut pending = String::new();
    // The statement does not end before this place in `pending`.
    let mut checked = 0;
    let mut is_first = true;
    loop {
        if input == Input::Terminal {
            let prompt = if pending.is_empty() {
                "literust> "
            } else {
                "     ...> "
            };
            write!(shell.out, "{prompt}")?;
            shell.out.flush()?;
        }
        let mut line = String::new();
        if lines.read_line(&mut line)? == 0 {
            break;
        }
        // Some programs on Windows write a byte order mark before the text.
        let line = line
            .strip_prefix('\u{feff}')
            .filter(|_| is_first)
            .unwrap_or(&line);
        is_first = false;
        if pending.is_empty() && line.starts_with('.') {
            if matches!(line.trim_end(), ".quit" | ".exit") {
                break;
            }
            let result = shell.dot_command(line.trim_end());
            shell.report(result)?;
            continue;
        }
        pending.push_str(line);
        let mut start = 0;
        loop {
            match end_of_statement(&pending, checked) {
                Ok(end) => {
                    let result = shell.statement(&pending[start..end]);
                    shell.report(result)?;
                    (start, checked) = (end, end);
                }
                Err(place) => {
                    checked = place - start;
                    break;
                }
            }
        }
        pending.drain(..start);
        if is_blank(&pending) {
            pending.clear();
            checked = 0;
        }
    }
    // The last statement does not need a semicolon.
    let result = shell.statement(&pending);
    shell.report(result)?;

    match shell.failed {
        0 => Ok(()),
        _ if input == Input::Terminal => Ok(()),
        1 => Err("1 statement failed".into()),
        failed => Err(format!("{failed} statements failed").into()),
    }
}

struct Shell<'a, W> {
    path: &'a Path,
    /// The database stays open, because a transaction can have many statements. It is `None`
    /// until the first command that needs it.
    db: Option<Database>,
    out: &'a mut W,
    show_headers: bool,
    show_stats: bool,
    /// How many statements had an error.
    failed: usize,
}

impl<W: Write> Shell<'_, W> {
    /// Shows an error of the database and goes on. Only a broken output ends the shell.
    fn report(&mut self, result: CliResult) -> CliResult {
        // The rows before the error must appear before it.
        self.out.flush()?;
        match result {
            Err(error) if error.is::<std::io::Error>() => Err(error),
            Err(error) => {
                eprintln!("error: {error}");
                self.failed += 1;
                Ok(())
            }
            Ok(()) => Ok(()),
        }
    }

    fn statement(&mut self, text: &str) -> CliResult {
        let statements = sql::parse(text).map_err(|error| with_marked_line(text, error))?;
        for statement in &statements {
            let db = open(&mut self.db, self.path)?;
            let before = db.cache_stats();
            match statement {
                Statement::Explain { mode, .. } => {
                    let rows = db.run(statement)?;
                    match mode {
                        ExplainMode::Bytecode => write_program(self.out, rows)?,
                        ExplainMode::QueryPlan => write_plan(self.out, rows)?,
                    }
                }
                _ if statement.is_query() => {
                    write_rows(self.out, db.run(statement)?, self.show_headers)?;
                }
                _ => {
                    db.change(statement)?;
                }
            }
            if self.show_stats {
                let after = db.cache_stats();
                let misses = after.misses - before.misses;
                let all = after.hits - before.hits + misses;
                writeln!(self.out, "pages: {all} used, {misses} read from the files")?;
            }
        }
        Ok(())
    }

    fn dot_command(&mut self, command: &str) -> CliResult {
        let words: Vec<&str> = command.split_whitespace().collect();
        match words.as_slice() {
            [".headers", "on"] => self.show_headers = true,
            [".headers", "off"] => self.show_headers = false,
            [".stats", "on"] => self.show_stats = true,
            [".stats", "off"] => self.show_stats = false,
            [".help"] => write!(self.out, "{HELP}")?,
            [".checkpoint"] => {
                if !open(&mut self.db, self.path)?.checkpoint()? {
                    return Err("another program uses the database".into());
                }
            }
            [".schema"] => {
                let schema = open(&mut self.db, self.path)?.schema()?;
                for sql in schema.iter().filter_map(|object| object.sql.as_ref()) {
                    writeln!(self.out, "{sql};")?;
                }
            }
            [".tables"] => {
                for object in open(&mut self.db, self.path)?.schema()? {
                    if object.kind == ObjectKind::Table {
                        writeln!(self.out, "{}", object.name)?;
                    }
                }
            }
            _ => return Err(format!("unknown command {command}, write .help for a list").into()),
        }
        Ok(())
    }
}

fn open<'a>(db: &'a mut Option<Database>, path: &Path) -> literust::Result<&'a mut Database> {
    match db {
        Some(db) => Ok(db),
        None => Ok(db.insert(Database::open(path)?)),
    }
}

fn write_rows(out: &mut impl Write, rows: Rows<'_>, show_headers: bool) -> CliResult {
    if show_headers {
        writeln!(out, "{}", rows.columns().join("|"))?;
    }
    for row in rows {
        let row = row?
            .iter()
            .map(text_of)
            .collect::<literust::Result<Vec<_>>>()?;
        writeln!(out, "{}", row.join("|"))?;
    }
    Ok(())
}

fn write_program(out: &mut impl Write, rows: Rows<'_>) -> CliResult {
    writeln!(out, "addr  opcode         operands")?;
    for row in rows {
        if let [address, opcode, operands] = row?.as_slice() {
            let (address, opcode) = (text_of(address)?, text_of(opcode)?);
            let line = format!("{address:<4}  {opcode:<13}  {}", text_of(operands)?);
            writeln!(out, "{}", line.trim_end())?;
        }
    }
    Ok(())
}

/// Shows a plan as a tree, like the shell of SQLite.
///
/// Every step is on the same level today, because there is only one table.
fn write_plan(out: &mut impl Write, rows: Rows<'_>) -> CliResult {
    let steps = rows
        .map(|row| row?.last().map_or(Ok(String::new()), text_of))
        .collect::<literust::Result<Vec<_>>>()?;
    if let Some((last, others)) = steps.split_last() {
        writeln!(out, "QUERY PLAN")?;
        for step in others {
            writeln!(out, "|--{step}")?;
        }
        writeln!(out, "`--{last}")?;
    }
    Ok(())
}

/// Returns how the shell shows a value.
///
/// Texts have no quotes. NULL is visible, because an empty text looks different from it.
fn text_of(value: &Value) -> literust::Result<String> {
    Ok(match value {
        Value::Null | Value::Blob(_) => value.to_string(),
        _ => value.to_text()?.unwrap_or_default().into_owned(),
    })
}

/// Returns the place after the first semicolon that ends a statement, or an error with the place
/// where the next search must start.
///
/// A semicolon in quotes or in a comment does not count. `from` is the start of the search.
fn end_of_statement(sql: &str, from: usize) -> Result<usize, usize> {
    let mut at = from;
    loop {
        let rest = &sql[at..];
        at += rest
            .find([';', '\'', '"', '`', '[', '-', '/'])
            .ok_or(sql.len())?;
        let rest = &sql[at..];
        let (open, close) = match rest.as_bytes() {
            [b';', ..] => return Ok(at + 1),
            [b'\'', ..] => (1, "'"),
            [b'"', ..] => (1, "\""),
            [b'`', ..] => (1, "`"),
            [b'[', ..] => (1, "]"),
            [b'-', b'-', ..] => (2, "\n"),
            [b'/', b'*', ..] => (2, "*/"),
            // A normal minus or slash.
            _ => {
                at += 1;
                continue;
            }
        };
        at += open + rest[open..].find(close).ok_or(at)? + close.len();
    }
}

/// Returns true if the text has only white space and complete comments.
fn is_blank(sql: &str) -> bool {
    let mut rest = sql.trim_start();
    loop {
        let after = if let Some(comment) = rest.strip_prefix("--") {
            comment.split_once('\n')
        } else if let Some(comment) = rest.strip_prefix("/*") {
            comment.split_once("*/")
        } else {
            return rest.is_empty();
        };
        match after {
            Some((_, after)) => rest = after.trim_start(),
            None => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{end_of_statement, is_blank};

    #[test]
    fn a_semicolon_ends_a_statement_only_outside_of_quotes_and_comments() {
        for (first, rest) in [
            ("SELECT 1;", " SELECT 2;"),
            (";", ";"),
            ("SELECT ';', 'it''s;';", "x"),
            ("SELECT \";\", `;`, [;];", ""),
            ("SELECT 1 -- one;\n;", ""),
            ("SELECT /* ; ' */ 6 / 2 - 1;", "\n"),
        ] {
            let sql = format!("{first}{rest}");
            assert_eq!(end_of_statement(&sql, 0), Ok(first.len()), "{sql}");
        }
        // The next search starts at the part that is still open.
        for (done, open) in [
            ("", ""),
            ("SELECT 1", ""),
            ("SELECT ", "';"),
            ("SELECT ", "[;"),
            ("SELECT 1 ", "-- ;"),
            ("", "/* ;"),
        ] {
            let sql = format!("{done}{open}");
            assert_eq!(end_of_statement(&sql, 0), Err(done.len()), "{sql}");
        }
        assert_eq!(end_of_statement("SELECT 1;;", 9), Ok(10));
    }

    #[test]
    fn comments_alone_are_blank() {
        for sql in ["", " \n", "-- a;\n", " /* b\n */ -- c\n\n"] {
            assert!(is_blank(sql), "{sql}");
        }
        for sql in ["a", ";", "-- a\nb", "/* a", "/* a */ b", "- 1"] {
            assert!(!is_blank(sql), "{sql}");
        }
    }
}
