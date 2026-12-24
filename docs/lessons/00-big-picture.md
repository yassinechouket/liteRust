# Lesson 0. The big picture

After this lesson, you can follow one SQL query down to the bytes on disk. You also know the eight ideas that the rest of the project explains.

You need Python 3. Run the lab first, because the lesson explains its output:

```console
python labs/lesson00_peek.py
```

## What SQLite is

SQLite is a library, not a server. Your program calls a function, and that function reads or writes one ordinary file. No network and no second process are involved.

Turso is a rewrite of SQLite in Rust. It keeps the SQL language and the file format, and it changes the inside. Its I/O is asynchronous, and its `BEGIN CONCURRENT` statement lets several transactions write at the same time.

Both contain two machines:

- A **compiler** turns SQL text into a small program.
- A **storage engine** keeps sorted rows in a file and protects them from crashes.

A virtual machine connects the two. It runs the program and calls the storage engine.

## A query is a program

The lab asks SQLite for the program behind this query:

```sql
SELECT name FROM users WHERE age > 50
```

SQLite 3.45.3 answers with this bytecode. The comments are mine.

```text
addr  opcode       p1  p2  p3
0     Init          0   9   0    jump to 9
1     OpenRead      0   2   0    open cursor 0 on the tree at page 2
2     Rewind        0   8   0    go to the first row, or jump to 8 if empty
3     Column        0   2   1    r[1] = column 2 (age)
4     Le            2   7   1    if r[1] <= r[2], jump to 7
5     Column        0   1   3    r[3] = column 1 (name)
6     ResultRow     3   1   0    output 1 register, starting at r[3]
7     Next          0   3   0    go to the next row and jump to 3
8     Halt          0   0   0    stop
9     Transaction   0   0   1    start a read transaction
10    Integer      50   2   0    r[2] = 50
11    Goto          0   1   0    jump to 1
```

Lines 3 to 7 are a `while` loop. Three details are worth your attention:

- The SQL says `age > 50`, but the program tests `<=`. The compiler inverts the condition, because the jump **skips** the row.
- The constant 50 is loaded once, at line 10, before the loop starts.
- The program reads `name` only after the row passes the test.

Now compare `WHERE id = 2`. The loop is gone:

```text
2     Integer       2   1   0    r[1] = 2
3     SeekRowid     0   6   1    find rowid r[1], or jump to 6
4     Column        0   1   2    r[2] = column 1 (name)
5     ResultRow     2   1   0    output r[2]
```

`id` is the key of the tree, so SQLite goes straight to the row. The choice between these two programs is the job of the **query planner**.

## A file is an array of pages

The lab database is 8,192 bytes long, which is two pages of 4,096 bytes. A page is the smallest unit that SQLite caches and logs.

- **Page 1** starts with a 100-byte file header. After it comes the `sqlite_schema` table, which lists every table and the page where its tree starts.
- **Page 2** holds the `users` table.

This is the start of page 2:

```text
0d 00 00 00 03 0f de 00   0f f6  0f ea  0f de
```

| Bytes | Meaning |
|-------|---------|
| `0d` | This page is a leaf of a table B-tree |
| `00 00` | No free block inside the page |
| `00 03` | The page holds 3 cells, which means 3 rows |
| `0f de` | The cell content starts at offset 4062 |
| `00` | No fragmented free bytes |
| `0f f6`, `0f ea`, `0f de` | Offsets of rows 1, 2, and 3 |

The list of offsets grows from the start of the page. The rows grow from the end of the page. The free space is in the middle, and the page is full when the two sides meet.

This design is called a **slotted page**. To insert a row in the middle, SQLite moves the 2-byte offsets and leaves the rows where they are.

## A row is 12 bytes

This is the row `(3, 'grace', 85)`:

```text
0a 03 04 00 17 01 67 72 61 63 65 55
```

| Bytes | Meaning |
|-------|---------|
| `0a` | The payload is 10 bytes long |
| `03` | The rowid is 3 |
| `04` | The record header is 4 bytes long, including this byte |
| `00` | Column `id` is NULL here, because the rowid already stores it |
| `17` | Column `name` is text. 0x17 is 23, and (23 - 13) / 2 = 5 bytes |
| `01` | Column `age` is a 1-byte integer |
| `67 72 61 63 65` | `grace` |
| `55` | 85 |

The type is stored with each value, not only with the column. For this reason, SQLite can store text in an `INTEGER` column.

The number 85 takes one byte. A larger number takes more bytes, up to eight.

## The eight ideas to understand

If you remember only one part of this project, choose this list.

1. **The page is the unit of everything.** Caching, logging, and tree nodes all use whole pages. (Steps 1 and 3)
2. **A B-tree is wide, so it is shallow.** An interior page of 4,096 bytes can point to about 400 children. With 100 rows in each leaf, three levels hold 400 x 400 x 100 = 16 million rows. A lookup reads three pages. (Steps 2 and 4)
3. **Memory is a cache of the disk.** The pager decides which pages stay in memory. No other layer knows where a page came from. (Step 3)
4. **SQL is compiled.** SQL says what you want. The bytecode says how to get it. (Steps 5 and 6)
5. **A crash can happen between any two writes.** A commit is safe because the log reaches the disk before the database file changes. (Step 8)
6. **A reader needs a fixed point in time.** The log keeps old pages readable while a writer adds new ones. (Step 8)
7. **An index is a second B-tree.** It trades slower writes and more space for faster reads. The planner must decide when to use it. (Step 9)
8. **Waiting is the expensive part.** Turso returns to the caller instead of blocking, and it keeps several versions of a row so that writers do not wait for each other. (Steps 11 and 12)

## Tools in this project

| Tool | Use |
|------|-----|
| `cargo test` | Runs the tests |
| `rusqlite` | Puts real SQLite inside the tests as the judge |
| `cargo clippy` | Finds common Rust mistakes |
| `cargo fmt` | Formats the code |
| `EXPLAIN` | Shows the bytecode of a query |
| `PRAGMA integrity_check` | Asks SQLite whether a file is correct |

## Exercises

Try each exercise before you open the answer.

1. Decode this row by hand: `08 01 04 00 13 01 61 64 61 24`

	<details><summary>Answer</summary>

	The payload is 8 bytes and the rowid is 1. The record header is 4 bytes. `00` is the NULL placeholder for `id`. `13` is 19, and (19 - 13) / 2 = 3 bytes of text. `01` is a 1-byte integer. The values are `ada` and 0x24, which is 36. The row is `(1, 'ada', 36)`.

	</details>

2. Row 1 is stored at offset `0f f6` and row 3 at offset `0f de`. Why does the first row have the highest offset?

	<details><summary>Answer</summary>

	Rows fill the page from the end toward the start. Row 1 was inserted first, so it is closest to the end. The offsets list keeps the rows in key order, wherever the rows are.

	</details>

3. Change the lab query to `WHERE age > 50 LIMIT 1` and run the lab again. Which new opcode stops the loop?

	<details><summary>Answer</summary>

	`DecrJumpZero`. It subtracts 1 from a counter register and jumps to the end when the counter reaches zero.

	</details>

## Read more

- [SQLite file format](https://www.sqlite.org/fileformat2.html). Read sections 1.3, 1.6, and 2.1 before step 1.
- [SQLite architecture](https://www.sqlite.org/arch.html). It is one short page.
- [SQLite bytecode](https://www.sqlite.org/opcode.html). Use it as a reference for opcodes.
- [Turso manual](https://github.com/tursodatabase/turso/blob/main/docs/manual.md). Appendix A describes the internals.
