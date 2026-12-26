# Architecture

This document describes the design that the steps in [PLAN.md](../PLAN.md) build toward. Steps 1 to 9 are finished. SQL can read and change one table at a time, and a planner chooses the index for it. A commit is safe against a crash.

## Layers

Each layer calls only the layer below it.

```text
            SQL text                                 rows
               |                                      ^
               v                                      |
  +-------------------------+                         |
  |  sql       lexer, parser|  text -> AST            |   step 5
  +-------------------------+                         |
               |                                      |
               v                                      |
  +-------------------------+                         |
  |  compile   planner,     |  AST -> bytecode        |   steps 6, 7, 9, 10
  |            code gen     |                         |
  +-------------------------+                         |
               |                                      |
               v                                      |
  +-------------------------------------------------------+
  |  vdbe      registers, cursors, one loop over opcodes  |  steps 6, 7, 9, 10
  +-------------------------------------------------------+
               |  seek, next, insert, delete
               v
  +-------------------------------------------------------+
  |  btree     keys and rows  ->  pages                   |  steps 2, 4, 9
  +-------------------------------------------------------+
               |  read page N, change page N
               v
  +-------------------------------------------------------+
  |  pager     cache, dirty pages, free pages, commit     |  steps 3, 8
  |  wal       log, recovery, checkpoint                  |
  +-------------------------------------------------------+
               |  read or write bytes at an offset
               v
  +-------------------------------------------------------+
  |  io        disk file, memory file, faulty test file   |  steps 3, 8, 11
  +-------------------------------------------------------+

     format    varint, record, header, page and cell layout  step 1, 2
               (used by btree, pager, and wal)
     schema    the list of tables, read from sqlite_schema   step 2
     database  opens a file, runs queries and changes        steps 2, 6, 7
```

## What each boundary hides

A layer is useful when the layer above it can forget something.

| Layer | The layer above can forget |
|-------|----------------------------|
| `io` | Which operating system runs, and whether the file is real |
| `pager` | Where a page is now: in the cache, in the log, or in the database file |
| `btree` | That pages exist. It sees sorted keys and rows |
| `vdbe` | How a cursor moves. It sees registers and jumps |
| `compile` | How SQL was written. It sees a tree |

The SQL layer has four parts. `sql::lexer` splits the text into tokens. `sql::parser` reads statements, and `sql::expression` reads expressions. `sql::print` writes a tree as SQL again. Several spellings give the same tree, so `compile` has fewer cases. The parser does not know which tables exist.

The compiler has seven parts. `compile::table` reads the columns and the rules of a table from its `CREATE TABLE` text, and `compile::index` does the same for an index. `compile::plan` chooses how to find the rows, and writes the loop around them. `compile::expression` writes the code for values and conditions. `compile::change` writes the code for `INSERT`, `UPDATE`, and `DELETE`, and `compile::create` the code for `CREATE`, `DROP INDEX`, and `ANALYZE`. `compile::builder` collects the instructions and fills in the jump targets at the end. The result is a `Program`, which does not change while it runs.

The machine is in `vdbe`. For a query, `vdbe::Rows` is an iterator around it. The machine stops at each `ResultRow` and goes on when the caller asks for the next row. For a change, `vdbe::execute` runs the program to its end, and then commits or rolls back. The machine borrows the pager only while it runs. `vdbe::insn` lists the instructions. `vdbe::current` finds the values in the record under a cursor, and decodes one only when an instruction reads it. `vdbe::operator`, `vdbe::pattern`, and `vdbe::function` calculate values. The rules for conversions and comparisons are in `value`, because the compiler and the machine both need them.

The B-tree has three parts of its own. `btree::write` changes rows, `btree::index` reads and changes index trees, and `btree::balance` splits and merges the pages of both kinds. After an error, they call `Pager::undo`, so a half-finished split is never committed.

The pager has four parts. `pager::cache` holds pages in memory and evicts unchanged ones. `pager::freelist` allocates and frees pages. `pager::wal` finds the newest version of a page in the log, and adds new ones. `pager::transaction` decides who may read and write, and holds the locks. The layout of the log is in `format::wal`.

The pager boundary matters most. In step 3, `commit` wrote changed pages into the database file. Since step 8, it writes them into the log. The B-tree code did not have to change for this.

## Files and locks

`io::Disk` opens the files that belong to one database:

| File | Content |
|------|---------|
| `file.db` | The pages as they were at the last checkpoint |
| `file.db-wal` | The log, with every page that has changed since then |
| `file.db-shm` | Nothing. A writer locks this file, so there is only one at a time |
| `file.db-journal` | Old pages of a transaction that SQLite did not finish. We only look whether it is there |

A reader has a shared lock on `file.db`. A writer also has the lock on `file.db-shm`. A checkpoint needs both files for itself, because it changes the database file, and empties the log at the end. The first commit to a database with a rollback journal also needs both, because SQLite does not notice a new log while it reads. [Lesson 8](lessons/08-transactions-and-recovery.md) explains why this is enough.

## Core types

These types carry data between layers. Later steps may add variants.

```rust
/// One SQL value. SQLite has exactly these five storage classes.
enum Value {
	Null,
	Integer(i64),
	Real(f64),
	Text(String),
	Blob(Vec<u8>),
}

/// The same, but the text or the bytes stay on their page. A comparison needs no copy.
enum ValueRef<'a> {
	Null,
	Integer(i64),
	Real(f64),
	Text(&'a str),
	Blob(&'a [u8]),
}

/// A page number. Pages count from 1, so 0 can never be a valid page.
struct PageNo(NonZeroU32);

/// What a B-tree page stores. Only interior pages have a right child.
enum PageKind {
	TableLeaf,
	IndexLeaf,
	TableInterior { right_child: PageNo },
	IndexInterior { right_child: PageNo },
}

/// One bytecode instruction. Each opcode has its own named operands,
/// so an instruction with missing operands does not compile.
enum Insn {
	OpenRead { cursor: usize, root: PageNo },
	Rewind { cursor: usize, if_empty: usize },
	Column { cursor: usize, column: usize, default: Value, dest: usize },
	ResultRow { start: usize, count: usize },
	Next { cursor: usize, if_more: usize },
	SeekIndex { cursor: usize, key: Vec<usize>, after: bool, if_none: usize },
	FollowIndex { index: usize, table: usize },
	Halt,
	// ...
}
```

## Path of one query

`SELECT name FROM users WHERE age > 50` moves through the layers in this order:

1. `sql` turns the text into an AST.
2. `compile` looks up `users` in the schema, and finds that its tree starts at page 2. There is no index on `age`, so the planner chooses a scan. Then `compile` emits bytecode.
3. `vdbe` runs the bytecode. `Rewind` asks for the first row.
4. `btree` moves a cursor to the first cell of the leftmost leaf page.
5. `pager` returns that page from the cache, or reads it through `io`.
6. `vdbe` compares `age` with 50 and emits a row when the test passes. `Next` continues the loop.

[Lesson 0](lessons/00-big-picture.md) shows the real bytecode and the real bytes for this query.

With an index on `age`, step 3 is different. `SeekIndex` jumps to the first entry after 50, and `FollowIndex` finds the row for each entry. [Lesson 9](lessons/09-indexes-and-the-planner.md) explains how the planner decides.

## Path of one change

`UPDATE users SET age = age + 1 WHERE age > 50` goes down through the same layers:

1. `compile` also reads the rules and the indexes of the table. It emits code that checks the rules, and that changes every index together with the table.
2. `vdbe` runs the first loop, which collects the rowids of the right rows in a list.
3. `vdbe` runs the second loop. For each rowid, it calculates the new row, checks the rules, and gives the record to `btree`.
4. `btree` changes pages in the cache of the `pager`. The files stay as they were.
5. At the end, `pager` adds the changed pages to the log and waits for the disk. After an error, it forgets them.
6. Later, a checkpoint copies the pages from the log into the database file.

Between steps 2 and 3, the connection takes the lock for writing. Between `BEGIN` and `COMMIT`, step 5 happens only once, at the end.

[Lesson 7](lessons/07-change-data-with-sql.md) explains why there are two loops.

## Map to the Turso source

Use this table to compare each module with the original. The sizes are lines of Rust, including tests inside the file, at Turso commit [`8f48234`](https://github.com/tursodatabase/turso/tree/8f48234efdc304a38ef53735082b6666cbe9221c).

| liteRust | Turso | Lines in Turso |
|----------|-------|---------------:|
| `format` | `core/storage/sqlite3_ondisk.rs` | 2,845 |
| `btree` | `core/storage/btree.rs` | 17,154 |
| `pager` | `core/storage/pager.rs` | 7,785 |
| `pager::cache` | `core/storage/page_cache.rs` | 2,436 |
| `pager::wal`, `pager::transaction` | `core/storage/wal.rs` | 11,333 |
| `sql` | `sqlite/parser/src/parser.rs` | 13,332 |
| `vdbe` | `core/vdbe/execute.rs` | 20,817 |
| `compile` | `core/translate/` | many files |
| `io` | `core/io/` | many files |
| MVCC | `core/mvcc/` | many files |

To check a size, clone Turso, check out that commit, and run `wc -l` on the file.

## Differences from Turso

- **I/O.** In Turso, storage functions return `IOResult`, which is either `Done(value)` or `IO(completion)`. The caller waits and calls again, so each function must save its progress in a state machine. liteRust blocks until step 11, because the algorithms are easier to read that way.
- **Balancing.** Turso has a fast path, `balance_quick`, for rows appended at the end of a table. liteRust starts with the general algorithm only.
- **Concurrency.** Turso shares the index of the log between its connections. In liteRust, each connection builds its own index from the log file, so many processes work without extra code. This is slower when the log is long.
