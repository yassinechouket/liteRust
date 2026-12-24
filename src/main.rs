//! The `literust` command line program.

use std::env;
use std::error::Error as StdError;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write as _};
use std::path::Path;
use std::process::ExitCode;

use literust::format::header::{self, AutoVacuum, DatabaseHeader, JournalMode, TextEncoding};
use literust::format::page::{PageHeader, PageKind, PageNo};
use literust::format::record;
use literust::{Error, Result};

const USAGE: &str = "\
Usage:
  literust info <file.db>      Show the database header and the header of page 1
  literust record <hex bytes>  Decode one record, such as: 04 00 17 01 67 72 61 63 65 55
";

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let output = match args.split_first() {
        Some((command, [path])) if command == "info" => info(Path::new(path)).map_err(Into::into),
        Some((command, hex)) if command == "record" && !hex.is_empty() => decode_record(hex),
        _ => {
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match output.and_then(|text| Ok(io::stdout().write_all(text.as_bytes())?)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn info(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    if file_len == 0 {
        return Ok("empty file: SQLite accepts it as a database with no tables\n".to_owned());
    }

    let mut start = [0; header::LEN];
    file.read_exact(&mut start)
        .map_err(|err| match err.kind() {
            ErrorKind::UnexpectedEof => Error::NotADatabase("it is shorter than 100 bytes"),
            _ => Error::Io(err),
        })?;
    let db = DatabaseHeader::parse(&start)?;
    let wal_has_data = wal_has_data(path);
    if db.is_truncated(file_len) && !wal_has_data {
        return Err(Error::Corrupt(
            "the file has fewer pages than its header says",
        ));
    }

    let page_size = db.page_size.get();
    let mut page = start.to_vec();
    file.take(u64::from(page_size) - header::LEN as u64)
        .read_to_end(&mut page)?;
    if page.len() < page_size as usize {
        return Err(Error::Corrupt("the file ends inside page 1"));
    }
    let root = PageHeader::parse(PageNo::FIRST, &page)?;

    let mut out = String::new();
    describe_header(&mut out, &db, file_len);
    if wal_has_data {
        out.push_str("note: the -wal file may hold newer changes than these numbers\n");
    }
    describe_root(&mut out, &root);
    Ok(out)
}

fn wal_has_data(path: &Path) -> bool {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    fs::metadata(wal).is_ok_and(|meta| meta.len() > 0)
}

fn describe_header(out: &mut String, db: &DatabaseHeader, file_len: u64) {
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

    line(out, "file size", format_args!("{file_len} bytes"));
    line(
        out,
        "page size",
        format_args!("{} bytes", db.page_size.get()),
    );
    line(out, "pages", db.pages_in_file(file_len));
    line(out, "free pages", db.freelist_count);
    line(
        out,
        "reserved space",
        format_args!("{} bytes per page", db.reserved_space),
    );
    line(out, "journal", journal);
    line(out, "text encoding", encoding);
    line(out, "auto vacuum", auto_vacuum);
    line(out, "change counter", db.change_counter);
    line(out, "schema cookie", db.schema_cookie);
    line(out, "schema format", db.schema_format);
    line(out, "user version", db.user_version);
    line(out, "application id", db.application_id);
    line(out, "written by", written_by);
}

fn describe_root(out: &mut String, root: &PageHeader) {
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
    out.push_str("\npage 1, the root of sqlite_schema\n");
    line(out, "kind", kind);
    line(out, "cells", root.cell_count);
    line(out, "cells start at", root.content_start);
    line(out, "gap", format_args!("{} bytes", root.gap()));
}

fn line(out: &mut String, name: &str, value: impl std::fmt::Display) {
    writeln!(out, "{name:<16}{value}").expect("writing to a String cannot fail");
}

fn decode_record(hex: &[OsString]) -> std::result::Result<String, Box<dyn StdError>> {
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

    let mut out = String::new();
    for (i, value) in record::decode(&bytes)?.iter().enumerate() {
        writeln!(out, "column {i}  {value}")?;
    }
    Ok(out)
}
