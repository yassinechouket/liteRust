//! The `literust` command line program.

mod shell;

use std::env;
use std::error::Error as StdError;
use std::ffi::{OsStr, OsString};
use std::fmt::Display;
use std::fs;
use std::io::{self, BufWriter, ErrorKind, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;

use literust::btree::TableCursor;
use literust::format::header::{AutoVacuum, JournalMode, PageSize, TextEncoding};
use literust::format::page::{PageHeader, PageKind, PageNo};
use literust::format::record;
use literust::format::wal::{HEADER_LEN, WalHeader};
use literust::pager::Pager;
use literust::schema::{ObjectKind, SCHEMA_TABLE};
use literust::{Database, Error, sql};

use shell::Input;

const USAGE: &str = "\
Usage:
  literust <file.db>                       Run SQL statements, one after the other
  literust info <file.db>                  Show the database header and the header of page 1
  literust tables <file.db>                List the tables with the size of their trees
  literust dump <file.db> <table>          Print the stored values of every row
  literust find <file.db> <table> <rowid>  Search for one row and show the pages on the way
  literust create <file.db>                Create a database without tables
  literust log <file.db>                   List the frames of the write-ahead log
  literust record <hex bytes>              Decode one record, such as: 04 00 17 01 67 72 61 63 65 55
  literust parse <sql>                     Show SQL with parentheses around every operator
";

/// The commands. A file with one of these names needs a path, such as `./info`.
const COMMANDS: [&str; 8] = [
    "info", "tables", "dump", "find", "create", "log", "record", "parse",
];

type CliResult = Result<(), Box<dyn StdError>>;

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let args: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
    let command = args.first().and_then(|command| command.to_str());

    let mut out = BufWriter::new(io::stdout().lock());
    let result = match (command, args.get(1..).unwrap_or_default()) {
        (Some("info"), [path]) => info(&mut out, Path::new(path)),
        (Some("tables"), [path]) => tables(&mut out, Path::new(path)),
        (Some("dump"), [path, table]) => dump(&mut out, Path::new(path), table),
        (Some("find"), [path, table, rowid]) => find(&mut out, Path::new(path), table, rowid),
        (Some("create"), [path]) => create(&mut out, Path::new(path)),
        (Some("log"), [path]) => log(&mut out, path),
        (Some("record"), hex) if !hex.is_empty() => decode_record(&mut out, hex),
        (Some("parse"), [text]) => parse(&mut out, text),
        // An option such as `--help` is not a file either.
        (Some(path), []) if !COMMANDS.contains(&path) && !path.starts_with('-') => {
            shell(&mut out, Path::new(path))
        }
        _ => {
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    // Rows that were read before an error are still worth showing.
    let result = result.and(out.flush().map_err(Into::into));

    match result {
        Ok(()) => ExitCode::SUCCESS,
        // The reader has seen enough, for example in `literust dump ... | head`.
        Err(err) if is_broken_pipe(err.as_ref()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn is_broken_pipe(err: &(dyn StdError + 'static)) -> bool {
    err.downcast_ref::<io::Error>()
        .is_some_and(|err| err.kind() == ErrorKind::BrokenPipe)
}

fn info(out: &mut impl Write, path: &Path) -> CliResult {
    let file_len = fs::metadata(path).map_err(Error::Io)?.len();
    if file_len == 0 {
        writeln!(
            out,
            "empty file: SQLite accepts it as a database with no tables"
        )?;
        return Ok(());
    }
    let pager = Pager::open(path)?;
    let root = PageHeader::parse(PageNo::FIRST, &pager.read_page(PageNo::FIRST)?)?;

    describe_header(out, &pager, file_len)?;
    if pager.has_hot_journal() {
        writeln!(
            out,
            "note: the -journal file shows an unfinished transaction"
        )?;
    }
    describe_root(out, &root)?;
    Ok(())
}

fn tables(out: &mut impl Write, path: &Path) -> CliResult {
    let db = Database::open(path)?;
    let schema = db.schema()?;
    let mut tables = vec![(SCHEMA_TABLE, db.table(SCHEMA_TABLE))];
    for object in &schema {
        if object.kind == ObjectKind::Table {
            tables.push((&object.name, db.rows(object)));
        }
    }

    let widths = tables.iter().map(|(name, _)| name.chars().count());
    let width = widths.max().unwrap_or(0);
    writeln!(
        out,
        "{:<width$}  {:>9}  {:>6}  {:>9}",
        "table", "root page", "levels", "rows"
    )?;
    for (name, table) in tables {
        match table {
            Ok(mut table) => {
                let (levels, rows) = measure(&mut table)?;
                let root = table.root().get();
                writeln!(out, "{name:<width$}  {root:>9}  {levels:>6}  {rows:>9}")?;
            }
            Err(err @ Error::Unsupported(_)) => writeln!(out, "{name:<width$}  {err}")?,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

/// Returns the number of levels in the tree and the number of rows.
fn measure(table: &mut TableCursor<'_>) -> literust::Result<(usize, u64)> {
    if !table.first()? {
        return Ok((1, 0)); // an empty table is one empty page
    }
    let levels = table.path().count();
    let mut rows = 1;
    while table.advance()? {
        rows += 1;
    }
    Ok((levels, rows))
}

fn dump(out: &mut impl Write, path: &Path, table: &OsStr) -> CliResult {
    let db = Database::open(path)?;
    let mut table = db.table(&table.to_string_lossy())?;
    table.first()?;
    while write_row(out, &table)? {
        table.advance()?;
    }
    Ok(())
}

fn find(out: &mut impl Write, path: &Path, table: &OsStr, rowid: &OsStr) -> CliResult {
    let rowid: i64 = rowid
        .to_str()
        .and_then(|rowid| rowid.parse().ok())
        .ok_or("a rowid must be a 64-bit integer")?;
    let db = Database::open(path)?;
    let mut table = db.table(&table.to_string_lossy())?;

    if !table.seek(rowid)? {
        match table.rowid() {
            Some(next) => writeln!(out, "no row {rowid}, the next one is {next}")?,
            None => writeln!(out, "no row {rowid}, and no row after it")?,
        }
        return Ok(());
    }
    let pages: Vec<String> = table.path().map(|page| page.get().to_string()).collect();
    writeln!(out, "pages  {}", pages.join(" -> "))?;
    write_row(out, &table)?;
    Ok(())
}

fn create(out: &mut impl Write, path: &Path) -> CliResult {
    let page_size = PageSize::DEFAULT;
    Pager::create_file(path, page_size)?;
    writeln!(
        out,
        "created a database with 1 page of {} bytes",
        page_size.get()
    )?;
    Ok(())
}

/// Writes the current row. Returns false if the cursor is not on a row.
fn write_row(out: &mut impl Write, table: &TableCursor<'_>) -> Result<bool, Box<dyn StdError>> {
    let (Some(rowid), Some(record)) = (table.rowid(), table.record()?) else {
        return Ok(false);
    };
    let values = record::decode(&record)?;
    write!(out, "{rowid}  (")?;
    for (i, value) in values.iter().enumerate() {
        let separator = if i == 0 { "" } else { ", " };
        write!(out, "{separator}{value}")?;
    }
    writeln!(out, ")")?;
    Ok(true)
}

/// Lists the frames of the log, also those that do not count.
fn log(out: &mut impl Write, path: &OsStr) -> CliResult {
    fs::metadata(path)?; // without a database, a missing log means nothing
    let mut log_path = path.to_owned();
    log_path.push("-wal");
    let log = match fs::read(log_path) {
        Err(err) if err.kind() == ErrorKind::NotFound => Vec::new(),
        log => log?,
    };
    let header = match log.first_chunk::<HEADER_LEN>() {
        Some(bytes) => WalHeader::parse(bytes)?,
        None => None,
    };
    let Some(header) = header else {
        writeln!(out, "the log is empty")?;
        return Ok(());
    };
    line(out, "page size", header.page_size.get())?;
    line(out, "salt", hex(&header.salt))?;
    writeln!(out, "\nframe   page  transaction")?;
    let frames = log[HEADER_LEN..].chunks(header.frame_len());
    let total = frames.len();
    let mut checksum = header.to_bytes().1;
    let mut valid = 0;
    let mut complete = 0;
    for bytes in frames.filter(|bytes| bytes.len() == header.frame_len()) {
        let Some(frame) = header.open_frame(bytes, checksum) else {
            break;
        };
        checksum = frame.checksum;
        valid += 1;
        write!(out, "{valid:>5}  {:>5}", frame.page.get())?;
        if let Some(pages) = frame.commit {
            complete = valid;
            write!(out, "  commit, the database has {pages} pages")?;
        }
        writeln!(out)?;
    }
    if valid > complete {
        let count = valid - complete;
        writeln!(out, "frames without a commit, which do not count: {count}")?;
    }
    if total > valid {
        let count = total - valid;
        writeln!(out, "frames that are damaged, cut, or old: {count}")?;
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    let digits: Vec<String> = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    digits.join(" ")
}

fn describe_header(out: &mut impl Write, pager: &Pager, file_len: u64) -> io::Result<()> {
    let db = pager.header();
    let journal = match db.journal_mode {
        JournalMode::Rollback => "rollback journal",
        JournalMode::Wal => "write-ahead log",
    };
    let encoding = match db.text_encoding {
        TextEncoding::Utf8 => "UTF-8",
        TextEncoding::Utf16Le => "UTF-16le",
        TextEncoding::Utf16Be => "UTF-16be",
    };
    let auto_vacuum = match db.auto_vacuum {
        AutoVacuum::None => "none",
        AutoVacuum::Full => "full",
        AutoVacuum::Incremental => "incremental",
    };
    let version = db.sqlite_version;
    let written_by = format!(
        "SQLite {}.{}.{}",
        version / 1_000_000,
        version / 1000 % 1000,
        version % 1000
    );

    line(out, "file size", format_args!("{file_len} bytes"))?;
    line(
        out,
        "page size",
        format_args!("{} bytes", db.page_size.get()),
    )?;
    line(out, "pages", pager.page_count())?;
    line(out, "free pages", db.freelist_count)?;
    line(
        out,
        "reserved space",
        format_args!("{} bytes per page", db.reserved_space),
    )?;
    line(out, "journal", journal)?;
    line(out, "log frames", pager.log_frames())?;
    line(out, "text encoding", encoding)?;
    line(out, "auto vacuum", auto_vacuum)?;
    line(out, "change counter", db.change_counter)?;
    line(out, "schema cookie", db.schema_cookie)?;
    line(out, "schema format", db.schema_format)?;
    line(out, "user version", db.user_version)?;
    line(out, "application id", db.application_id)?;
    line(out, "written by", written_by)
}

fn describe_root(out: &mut impl Write, root: &PageHeader) -> io::Result<()> {
    let kind = match root.kind {
        PageKind::TableLeaf => "table leaf".to_owned(),
        PageKind::IndexLeaf => "index leaf".to_owned(),
        PageKind::TableInterior { right_child } => {
            format!("table interior, right child is page {}", right_child.get())
        }
        PageKind::IndexInterior { right_child } => {
            format!("index interior, right child is page {}", right_child.get())
        }
    };
    writeln!(out, "\npage 1, the root of sqlite_schema")?;
    line(out, "kind", kind)?;
    line(out, "cells", root.cell_count)?;
    line(out, "cells start at", root.content_start)?;
    line(out, "gap", format_args!("{} bytes", root.gap()))
}

fn line(out: &mut impl Write, name: &str, value: impl Display) -> io::Result<()> {
    writeln!(out, "{name:<16}{value}")
}

fn parse(out: &mut impl Write, text: &OsStr) -> CliResult {
    let text = text.to_str().ok_or("the SQL is not UTF-8")?;
    for statement in sql::parse(text).map_err(|error| with_marked_line(text, error))? {
        writeln!(out, "{statement};")?;
    }
    Ok(())
}

/// Adds the wrong line to a syntax error, with a mark under the wrong part.
fn with_marked_line(text: &str, error: Error) -> Box<dyn StdError> {
    let Error::Syntax { position, .. } = error else {
        return error.into();
    };
    let start = text[..position]
        .rfind('\n')
        .map_or(0, |newline| newline + 1);
    let line = text[start..].lines().next().unwrap_or_default();
    // A tab has no fixed width, so it must stay a tab.
    let space: String = text[start..position]
        .chars()
        .map(|c| if c == '\t' { '\t' } else { ' ' })
        .collect();
    format!("{error}\n  {line}\n  {space}^").into()
}

/// Starts the shell.
fn shell(out: &mut impl Write, path: &Path) -> CliResult {
    // The shell opens the file with the first statement. A wrong file should fail before that.
    Database::open(path)?;
    let stdin = io::stdin();
    let input = if stdin.is_terminal() {
        Input::Terminal
    } else {
        Input::Pipe
    };
    shell::run(path, stdin.lock(), out, input)
}

fn decode_record(out: &mut impl Write, hex: &[&OsStr]) -> CliResult {
    let digits: Vec<u8> = hex
        .iter()
        .flat_map(|arg| arg.as_encoded_bytes())
        .copied()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    let (pairs, unpaired) = digits.as_chunks::<2>();
    let bytes: Vec<u8> = pairs
        .iter()
        .map(|&[high, low]| {
            let digit = |byte: u8| char::from(byte).to_digit(16);
            u8::try_from(digit(high)? * 16 + digit(low)?).ok()
        })
        .collect::<Option<_>>()
        .filter(|_| unpaired.is_empty())
        .ok_or("a record needs pairs of hex digits, such as 0a ff")?;

    for (i, value) in record::decode(&bytes)?.iter().enumerate() {
        writeln!(out, "column {i}  {value}")?;
    }
    Ok(())
}
