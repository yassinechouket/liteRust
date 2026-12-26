# Lesson 1. Bytes on disk

After this lesson, you can read a SQLite file header and decode any row by hand. You also know why SQLite chose these encodings.

This step adds the first Rust code. It turns bytes into typed values, and it does not follow the tree yet.

| File | Job |
|------|-----|
| [`src/format/varint.rs`](../../src/format/varint.rs) | Integers that use 1 to 9 bytes |
| [`src/format/record.rs`](../../src/format/record.rs) | One row |
| [`src/format/header.rs`](../../src/format/header.rs) | The first 100 bytes of the file |
| [`src/format/page.rs`](../../src/format/page.rs) | The start of every B-tree page |
| [`src/value.rs`](../../src/value.rs) | The five kinds of SQL values |
| [`src/main.rs`](../../src/main.rs) | The `info` and `record` commands |

## Try it first

Create the small database from lesson 0, then look at it with your own program:

```console
python labs/lesson00_peek.py
cargo run -q -- info labs/peek.db
cargo run -q -- record 04 00 17 01 67 72 61 63 65 55
```

The last command decodes the row that you saw in lesson 0:

```text
column 0  NULL
column 1  'grace'
column 2  85
```

## The problem

A row can hold a small number, a long text, or nothing. Two simple designs both fail:

- **Fixed sizes.** If every integer uses 8 bytes, the number 5 wastes 7 of them. Fewer rows fit on a page, so a query reads more pages.
- **Text for everything.** JSON or CSV must be parsed on every read, and a reader cannot jump to the third column.

SQLite needs a format that is small and that still lets a reader skip columns. It uses two tools: varints and serial types.

## Algorithm 1. Varints

A varint uses fewer bytes for smaller numbers. Each byte holds 7 bits of the number. The top bit means "another byte follows".

Here is how 300 becomes two bytes:

```text
300 in binary          1 0010 1100
split into 7 bits      0000010   0101100
add the "more" bit    10000010  00101100
in hex                      82        2c
```

To read it back, the loop shifts the result left by 7 and adds the next 7 bits:

```rust
value = value << 7 | (u64::from(byte) & PAYLOAD);
if byte & MORE == 0 {
	return Some((value, i + 1));
}
```

| Value | Bytes |
|------:|-------|
| 1 | `01` |
| 127 | `7f` |
| 128 | `81 00` |
| 16,383 | `ff 7f` |
| 16,384 | `81 80 00` |

**The special ninth byte.** Eight bytes of 7 bits hold 56 bits, so 8 bits are left for a 64-bit number. SQLite stores all 8 of them in the ninth byte. It needs no "more" bit, because no varint is longer than 9 bytes. A design that always uses 7 bits, such as LEB128, needs 10 bytes for the same number.

**The cost.** A negative rowid always uses 9 bytes, because its top bit is set. Rowids normally start at 1 and go up, so this case is rare.

## Algorithm 2. Serial types

A record has a header and a body. The header holds one number for each column, and that number gives the type and the length together.

```text
04      00    17      01     67 72 61 63 65    55
header  NULL  text,   1-byte g  r  a  c  e     85
length        5 bytes int
|<------- header ---------->|<----- body ----->|
```

| Code | Meaning | Body bytes |
|-----:|---------|-----------:|
| 0 | NULL | 0 |
| 1, 2, 3, 4 | Integer | 1, 2, 3, 4 |
| 5, 6 | Integer | 6, 8 |
| 7 | Real, IEEE 754 | 8 |
| 8 | The integer 0 | 0 |
| 9 | The integer 1 | 0 |
| 10, 11 | Reserved | none |
| 12, 14, 16, ... | Blob | (code - 12) / 2 |
| 13, 15, 17, ... | Text | (code - 13) / 2 |

This design has four good properties:

- **It is compact.** The writer picks the smallest type that fits. The values 0 and 1 use no body bytes, which helps columns that hold true or false.
- **It can skip.** To find column 3, a reader adds the lengths of columns 1 and 2. It does not decode them.
- **One number holds two facts.** Blob codes are even and text codes are odd, so the lowest bit is the type and the rest is the length.
- **The type belongs to the value.** Two rows can store different types in the same column.

The bytes below come from a file that SQLite wrote:

| Value | Record | Body bytes |
|-------|--------|-----------:|
| 0 | `02 08` | 0 |
| 127 | `02 01 7f` | 1 |
| 128 | `02 02 00 80` | 2 |
| 8,388,607 | `02 03 7f ff ff` | 3 |
| 2,147,483,648 | `02 05 00 00 80 00 00 00` | 6 |

### Sign extension

The number -2 is stored as the single byte `fe`. To make it an `i64`, you need 7 more bytes. They must be copies of the sign bit:

```text
fe  ->  ff ff ff ff ff ff ff fe  =  -2     correct
fe  ->  00 00 00 00 00 00 00 fe  =  254    wrong
```

See `decode_integer` in `record.rs`. One function handles all six integer sizes.

### The header that counts itself

The header length includes the varint that stores it. Take a table with 127 columns that are all NULL. The types use 127 bytes, and the length varint adds 1, which gives 128. But 128 needs a 2-byte varint, so the real length is 129.

The function `header_len` handles this case. The test `header_length_matches_sqlite_for_wide_tables` checks it against SQLite near 128 columns.

## The database header

Page 1 starts with 100 bytes that describe the whole file. These fields matter most:

| Offset | Field | Why it exists |
|-------:|-------|---------------|
| 0 | `SQLite format 3\0` | Identifies the file type |
| 16 | Page size | Nothing else can be read without it |
| 18, 19 | Write and read version | An old SQLite can refuse a file from a newer one |
| 20 | Reserved space per page | Room for extensions. Turso stores encryption data there |
| 24 | Change counter | Other processes notice that their cache is old |
| 28 | Page count | The size of the database |
| 32, 36 | Free page list | Unused pages to use again (step 3) |
| 40 | Schema cookie | Prepared statements notice that a table changed |
| 56 | Text encoding | UTF-8 or UTF-16 |

Two fields have a trick inside:

- **Page size 65,536.** The field has 2 bytes, and the largest 2-byte number is 65,535. SQLite writes 1 to mean 65,536. The page header has the same problem and writes 0 for the offset 65,536.
- **A page count that can lie.** SQLite versions before 3.7.0 did not know about the page count, so they changed the file without updating it. Newer versions also store the change counter a second time at offset 92. If the two copies differ, an old version wrote last, and the page count is stale. Our parser then returns `None`, and `pages_in_file` uses the file size.

This is how a format stays compatible for 20 years. Old programs ignore the new field, and new programs can detect that an old one was there.

A valid page count is also a check. If the count is larger than the file, the end of the file is lost, and `info` reports corruption. There is one exception. After a crash, the missing pages can still be in the write-ahead log, which step 8 explains.

## Rust ideas in this step

**Enums that carry data.** Only interior pages have a right child. A struct with an optional field would allow a leaf page that has one. This enum does not:

```rust
enum PageKind {
	TableLeaf,
	IndexLeaf,
	TableInterior { right_child: PageNo },
	IndexInterior { right_child: PageNo },
}
```

**Parse once, then trust the type.** Page number 0 means "no page". `PageNo` wraps a `NonZeroU32`, so a function that receives a `PageNo` never checks for 0 again. `Option<PageNo>` is also as small as a `u32`, because Rust uses 0 for `None`.

**A slice as a cursor.** `Fields` keeps the rest of the header in the slice `types`, and makes it shorter as it reads. The end of the header is then the end of the slice, so no code can read past it.

**Lengths from a file are not trusted.** A damaged file can claim that a text has 2^60 bytes. `Fields` compares each length with the end of the record, and only then can a value allocate memory.

**`try_from` or `as`.** `as` cuts a number that does not fit and says nothing. `u8::try_from(300)` returns an error. Clippy reports a risky `as` in this project.

## How this step is tested

A test that compares the code with itself proves little. The judge here is real SQLite, which runs inside the tests through `rusqlite`.

| Test | What it proves |
|------|----------------|
| `records_have_the_same_bytes_as_sqlite` | Our encoder writes exactly the bytes that SQLite writes, for edge cases and 250 random rows |
| `accepts_and_rejects_the_same_headers_as_sqlite` | We change the first 24 bytes one at a time, 480 times in total. SQLite and liteRust agree each time |
| `fields_match_the_pragmas_of_sqlite` | Header fields equal the `PRAGMA` values for 11 kinds of databases |
| `page_headers_match_dbstat` | For every page of a database with 41 tables and an index, our page header agrees with `dbstat`, a table in which SQLite reports its own page layout |
| `damaged_records_never_panic` | 20,000 damaged records return a value or an error |

Tests can also be wrong. To check them, I planted 37 bugs in a copy of the code, one at a time, and ran the tests after each one. This method is called **mutation testing**. The first tests missed several bugs, and two of the reasons are common:

- **The code was its own judge.** One test compared `varint::len` with `varint::write`. Both had the same bug, so they agreed. The test now compares with SQLite.
- **The input failed for another reason.** One test used a record with a broken header, but its body was also too short. The record was rejected even when the header check was gone. The input now breaks only one rule.

The final tests catch all 37.

## Compare with Turso

Open [`sqlite3_ondisk.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/storage/sqlite3_ondisk.rs) and look for these differences:

- **Speed.** `read_varint` has separate code for 1, 2, and 3 bytes, because almost every varint is short. Ours is one loop.
- **Copies.** `read_value` returns a `ValueRef` that points into the page. Our `Value` copies the text. A copy is simpler, but it costs memory for each row.
- **The header.** Turso's `DatabaseHeader` has the same memory layout as the 100 bytes, so it needs no parsing. Our parser converts the fields into types that cannot hold a bad value.
- **Strictness.** Turso rejects a 9-byte varint if the value would fit in 8 bytes. We accept it, as SQLite does. Turso and liteRust both reject text that is not valid UTF-8, and SQLite returns it unchanged.

## Exercises

Check your answers with `cargo run -q -- record <bytes>`.

1. Decode this record by hand: `05 00 11 02 09 68 69 03 e8`

	<details><summary>Answer</summary>

	The header is 5 bytes. The types are NULL, text of (17 - 13) / 2 = 2 bytes, a 2-byte integer, and the integer 1. The body is `68 69`, which is `hi`, and `03 e8`, which is 1000. The row is `(NULL, 'hi', 1000, 1)`.

	</details>

2. Encode the row `('é', -2)`. The letter é is `c3 a9` in UTF-8.

	<details><summary>Answer</summary>

	`03 11 01 c3 a9 fe`. The text length counts bytes and not letters, so the type is 13 + 2 x 2 = 17, which is `11` in hex.

	</details>

3. How many body bytes does 1,099,511,627,776 (2^40) use? Why not 5?

	<details><summary>Answer</summary>

	It uses 6. A signed 5-byte integer stops at 2^39 - 1, and SQLite has no 5-byte type anyway. The next type is code 5, which has 6 bytes.

	</details>

4. In `varint::len`, change `1..=56` to `1..=55` and run `cargo test`. Which numbers are now wrong?

	<details><summary>Answer</summary>

	Numbers that need exactly 56 bits, from 2^55 to 2^56 - 1. They fit in 8 bytes, but the code now writes 9. The value still reads back correctly, so a round-trip test passes. Only the tests that know the correct bytes fail: `known_encodings` and `records_have_the_same_bytes_as_sqlite`.

	</details>

5. A table has one column, `price REAL`, and you insert 3.0. SQLite stores the record `02 01 03`. What happened to the real number?

	<details><summary>Answer</summary>

	SQLite stored the integer 3 in 1 byte instead of a real in 8 bytes. It knows the column type from the schema, and it converts the value back to 3.0 when you read it. The test `a_real_column_can_store_an_integer` shows it. In step 6, our `SELECT` must do the same conversion.

	</details>

## Read more

- [Database header](https://www.sqlite.org/fileformat2.html#the_database_header), section 1.3 of the file format
- [Record format](https://www.sqlite.org/fileformat2.html#record_format), section 2.1
- [B-tree pages](https://www.sqlite.org/fileformat2.html#b_tree_pages), section 1.6. Read it before step 2.
