use literust::Error;
use literust::format::header::{AutoVacuum, DatabaseHeader, JournalMode, TextEncoding};
use literust::format::page::{PageHeader, PageNo};
use rusqlite::ErrorCode;

use crate::support::{Rng, TempDb, pragma};

fn parse(file: &[u8]) -> literust::Result<DatabaseHeader> {
    DatabaseHeader::parse(file.first_chunk().unwrap())
}

/// Names and SQL for databases with different headers.
const SETUPS: [(&str, &str); 11] = [
    ("defaults", "CREATE TABLE t(a)"),
    ("page_512", "PRAGMA page_size = 512; CREATE TABLE t(a)"),
    ("page_65536", "PRAGMA page_size = 65536; CREATE TABLE t(a)"),
    ("utf16le", "PRAGMA encoding = 'UTF-16le'; CREATE TABLE t(a)"),
    ("utf16be", "PRAGMA encoding = 'UTF-16be'; CREATE TABLE t(a)"),
    ("wal", "PRAGMA journal_mode = WAL; CREATE TABLE t(a)"),
    (
        "vacuum_full",
        "PRAGMA auto_vacuum = FULL; CREATE TABLE t(a)",
    ),
    (
        "vacuum_incremental",
        "PRAGMA auto_vacuum = INCREMENTAL; CREATE TABLE t(a)",
    ),
    ("no_table", "PRAGMA user_version = 5"),
    (
        "ids",
        "PRAGMA user_version = -7; PRAGMA application_id = 252006; CREATE TABLE t(a);
             PRAGMA schema_version = -5",
    ),
    (
        "free_pages",
        "CREATE TABLE t(a); CREATE TABLE big(a);
             INSERT INTO big VALUES (zeroblob(50000)); DROP TABLE big",
    ),
];

#[test]
fn fields_match_the_pragmas_of_sqlite() {
    for (name, sql) in SETUPS {
        let db = TempDb::create(&format!("fields_{name}"), sql);
        let file = db.read();
        let header = parse(&file).unwrap();
        let conn = db.connect();

        assert_eq!(
            header.page_size.get(),
            pragma::<u32>(&conn, "page_size"),
            "{name}"
        );
        assert_eq!(
            header.page_count,
            Some(pragma(&conn, "page_count")),
            "{name}"
        );
        assert_eq!(
            header.freelist_count,
            pragma::<u32>(&conn, "freelist_count"),
            "{name}"
        );
        // The first free page lists the others. Bytes 4 to 7 of it say how many.
        let listed = header.first_freelist_page.map_or(0, |first| {
            let page = &file[(first.get() as usize - 1) * header.page_size.get() as usize..];
            1 + u32::from_be_bytes(page[4..8].try_into().unwrap())
        });
        assert_eq!(listed, header.freelist_count, "{name}");
        let schema_format = if name == "no_table" { 0 } else { 4 };
        assert_eq!(header.schema_format, schema_format, "{name}");
        assert_eq!(
            header.schema_cookie,
            pragma::<i32>(&conn, "schema_version"),
            "{name}"
        );
        assert_eq!(
            header.user_version,
            pragma::<i32>(&conn, "user_version"),
            "{name}"
        );
        assert_eq!(
            header.application_id,
            pragma::<i32>(&conn, "application_id"),
            "{name}"
        );
        assert_eq!(
            i64::from(header.sqlite_version),
            i64::from(rusqlite::version_number()),
            "{name}"
        );

        let encoding = match header.text_encoding {
            TextEncoding::Utf8 => "UTF-8",
            TextEncoding::Utf16Le => "UTF-16le",
            TextEncoding::Utf16Be => "UTF-16be",
        };
        assert_eq!(encoding, pragma::<String>(&conn, "encoding"), "{name}");

        let auto_vacuum = match header.auto_vacuum {
            AutoVacuum::None => 0,
            AutoVacuum::Full => 1,
            AutoVacuum::Incremental => 2,
        };
        assert_eq!(auto_vacuum, pragma::<i32>(&conn, "auto_vacuum"), "{name}");

        let journal = match header.journal_mode {
            JournalMode::Rollback => "delete",
            JournalMode::Wal => "wal",
            JournalMode::Versions => unreachable!("SQLite does not have this mode"),
        };
        assert_eq!(journal, pragma::<String>(&conn, "journal_mode"), "{name}");
    }
}

#[test]
fn a_written_header_has_the_same_bytes_as_in_sqlite() {
    for (name, sql) in SETUPS {
        let file = TempDb::create(&format!("write_header_{name}"), sql).read();
        let mut expected = *file.first_chunk::<100>().unwrap();
        let mut written = [0xff; 100];
        for not_parsed in [48..56, 64..68, 72..92] {
            written[not_parsed.clone()].copy_from_slice(&expected[not_parsed]);
        }
        parse(&file).unwrap().write(&mut written);
        if name == "no_table" {
            expected[59] = 1; // SQLite writes the encoding with the first table
        }
        assert_eq!(written, expected, "{name}");
    }
}

/// Changes each of the first 24 bytes and checks that both sides agree
/// on whether the file is still a database.
#[test]
fn accepts_and_rejects_the_same_headers_as_sqlite() {
    for page_size in [512, 4096] {
        let db = TempDb::create(
            &format!("mutated_{page_size}"),
            &format!("PRAGMA page_size = {page_size}; CREATE TABLE t(a)"),
        );
        let original = db.read();
        let (mut accepted, mut rejected) = (0, 0);

        for at in 0..24 {
            for value in [0, 1, 2, 3, 16, 32, 33, 64, 128, 255] {
                let mut file = original.clone();
                file[at] = value;
                db.write(&file);

                let conn = db.connect();
                let sqlite = conn.query_row("PRAGMA schema_version", [], |_| Ok(()));
                let sqlite = sqlite.err().and_then(|err| err.sqlite_error_code());
                let ours = parse(&file);
                let context = format!("page size {page_size}, byte {at} = {value}: {ours:?}");

                let expected = match &ours {
                    Err(Error::NotADatabase(_)) => Some(ErrorCode::NotADatabase),
                    Ok(header) if header.is_truncated(file.len() as u64) => {
                        Some(ErrorCode::DatabaseCorrupt)
                    }
                    Ok(_) => None,
                    Err(err) => panic!("{err}, {context}"),
                };
                assert_eq!(sqlite, expected, "{context}");
                match ours {
                    Ok(header) => {
                        accepted += 1;
                        assert_eq!(
                            header.read_only,
                            conn.is_readonly("main").unwrap(),
                            "{context}"
                        );
                    }
                    Err(_) => rejected += 1,
                }
            }
        }
        // Without both outcomes, the comparison above would prove nothing.
        assert!(
            accepted > 20 && rejected > 100,
            "{accepted} accepted, {rejected} rejected"
        );
    }
}

#[test]
fn a_stale_page_count_is_ignored() {
    let db = TempDb::create("stale_count", "CREATE TABLE t(a); CREATE TABLE u(a)");
    let original = db.read();
    assert_eq!(parse(&original).unwrap().page_count, Some(3));

    let mut old_writer = original.clone();
    old_writer[31] = 2; // the page count says 2
    old_writer[95] ^= 0xff; // version-valid-for no longer matches the change counter
    let mut no_count = original;
    no_count[31] = 0;

    for (name, file) in [("old writer", old_writer), ("no count", no_count)] {
        db.write(&file);
        let header = parse(&file).unwrap();
        assert_eq!(header.page_count, None, "{name}");
        assert_eq!(header.pages_in_file(file.len() as u64), 3, "{name}");
        assert_eq!(pragma::<u32>(&db.connect(), "page_count"), 3, "{name}");
    }
}

#[test]
fn counters_follow_the_changes_of_sqlite() {
    let db = TempDb::create("counters", "CREATE TABLE t(a)");
    let before = parse(&db.read()).unwrap();

    db.connect()
        .execute_batch("INSERT INTO t VALUES (1)")
        .unwrap();
    let row_added = parse(&db.read()).unwrap();
    assert_eq!(row_added.change_counter, before.change_counter + 1);
    assert_eq!(row_added.schema_cookie, before.schema_cookie);

    db.connect().execute_batch("CREATE TABLE u(a)").unwrap();
    let table_added = parse(&db.read()).unwrap();
    assert_eq!(table_added.change_counter, before.change_counter + 2);
    assert_eq!(table_added.schema_cookie, before.schema_cookie + 1);
}

#[test]
fn reserved_space_shortens_every_page() {
    let db = TempDb::with_reserved_space("reserved", 4096, 32);
    let conn = db.connect();
    conn.execute_batch("CREATE TABLE t(a)").unwrap();
    assert_eq!(pragma::<String>(&conn, "integrity_check"), "ok");

    let file = db.read();
    assert_eq!(parse(&file).unwrap().reserved_space, 32);
    let page = PageHeader::parse(PageNo::new(2).unwrap(), &file[4096..]).unwrap();
    assert_eq!(page.content_start, 4096 - 32);
}

#[test]
fn rejects_formats_that_do_not_exist() {
    let db = TempDb::create("unknown_format", "CREATE TABLE t(a)");
    let original = db.read();

    let mut file = original.clone();
    file[47] = 5; // the schema format
    db.write(&file);
    assert!(matches!(parse(&file), Err(Error::NotADatabase(_))));
    let sqlite = db.connect().query_row("SELECT * FROM t", [], |_| Ok(()));
    assert!(
        sqlite
            .unwrap_err()
            .to_string()
            .contains("unsupported file format")
    );

    // SQLite looks only at the low 2 bits here, but the specification allows only 1, 2, and 3.
    let mut file = original;
    file[59] = 4; // the text encoding
    assert!(matches!(parse(&file), Err(Error::NotADatabase(_))));
}

#[test]
fn random_bytes_never_panic() {
    let db = TempDb::create("random_header", "CREATE TABLE t(a)");
    let original = db.read();
    let mut rng = Rng(1);
    for _ in 0..20_000 {
        let mut file = original.clone();
        for _ in 0..4 {
            let at = rng.below(112);
            file[at] = rng.next().to_le_bytes()[0];
        }
        let _ = parse(&file);
        let _ = PageHeader::parse(PageNo::FIRST, &file[..4096]);
        let _ = PageHeader::parse(PageNo::new(2).unwrap(), &file[rng.below(112)..]);
    }
}
