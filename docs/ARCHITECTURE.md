# Architecture

This document describes the design that the steps in [PLAN.md](../PLAN.md) build toward. All 12 steps are finished. SQL can join, group, and sort the rows of many tables, and a planner chooses the indexes and the order of the loops. A commit is safe against a crash. A table scan can give the thread back while it waits for the disk. Many threads can change rows at the same time.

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
  |  mvcc      new versions of rows, next to the B-trees  |  step 12, only with
  |            conflicts, row log                         |  a version store
  +-------------------------------------------------------+
               |  the same, for everything that is not new
               v
  +-------------------------------------------------------+
  |  btree     keys and rows  ->  pages                   |  steps 2, 4, 9, 10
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
  |  io        disk file, memory file, simulated disk     |  steps 3, 8, 11
  +-------------------------------------------------------+

     format    varint, record, header, page and cell layout  step 1, 2
               (used by btree, pager, and wal)
     schema    the list of tables, read from sqlite_schema   step 2
     sorter    sorts rows in memory and in temporary files   step 10
               (used by vdbe, next to btree)
     database  opens a file, runs queries and changes        steps 2, 6, 7, 12
```

## What each boundary hides

A layer is useful when the layer above it can forget something.

| Layer | The layer above can forget |
|-------|----------------------------|
| `io` | Which operating system runs, and whether the file and the time are real |
| `pager` | Where a page is now: in the cache, in the log, or in the database file |
| `btree` | That pages exist. It sees sorted keys and rows |
| `mvcc` | Whether a row is in the B-tree or only in memory, and that others change rows too |
| `sorter` | Whether the rows fit into memory, and every rule about their order |
| `vdbe` | How a cursor moves. It sees registers and jumps |
| `compile` | How SQL was written. It sees a tree |

The SQL layer has four parts. `sql::lexer` splits the text into tokens. `sql::parser` reads statements, and `sql::expression` reads expressions. `sql::print` writes a tree as SQL again. Several spellings give the same tree, so `compile` has fewer cases. The parser does not know which tables exist.

The compiler has nine parts. `compile::table` reads the columns and the rules of a table from its `CREATE TABLE` text, and `compile::index` does the same for an index. `compile::select` finds out what each name in a query means, and connects the stations of the query. `compile::plan` chooses how to find the rows and in which order, and writes the loops around them. `compile::aggregate` writes the code for groups. `compile::expression` writes the code for values and conditions. `compile::change` writes the code for `INSERT`, `UPDATE`, and `DELETE`, and `compile::create` the code for `CREATE`, `DROP INDEX`, and `ANALYZE`. `compile::builder` collects the instructions and fills in the jump targets at the end. The result is a `Program`, which does not change while it runs.

The machine is in `vdbe`. For a query, `vdbe::Rows` is an iterator around it. The machine stops at each `ResultRow` and goes on when the caller asks for the next row. For a change, `vdbe::execute` runs the program to its end, and then commits or rolls back. The machine borrows the pager only while it runs. `vdbe::insn` lists the instructions. `vdbe::current` finds the values in the record under a cursor, and decodes one only when an instruction reads it. `vdbe::operator`, `vdbe::pattern`, and `vdbe::function` calculate values. `vdbe::aggregate` makes one value from many rows. The rules for conversions and comparisons are in `value`, because the compiler and the machine both need them.

The sorter has two parts. `sorter::key` encodes a key so that a comparison of bytes gives the order of the query. `sorter::merge` writes sorted runs to a temporary file, and merges them. The sorter does not use the pager, because its rows are not part of the database.

The B-tree has four parts of its own. `btree::write` changes rows, `btree::index` reads and changes index trees, and `btree::balance` splits and merges the pages of both kinds. `btree::load` builds a new index from sorted entries. After an error, they call `Pager::undo`, so a half-finished split is never committed.

The version store has five parts. `mvcc` itself has the versions, the clock, and the search for conflicts. `mvcc::cursor` merges a B-tree with the new versions, and every cursor of the machine goes through it. Without a store, it only calls the B-tree. `mvcc::key` turns rowids and index entries into keys that can be compared as bytes. `mvcc::log` knows the layout of the row log. `mvcc::connection` does the work with the files, and it is the only part that several connections must do in turns.

The pager has four parts. `pager::cache` holds pages in memory and evicts unchanged ones. `pager::freelist` allocates and frees pages. `pager::wal` finds the newest version of a page in the log, and adds new ones. `pager::transaction` decides who may read and write, and holds the locks. The layout of the log is in `format::wal`.

The pager boundary matters most. In step 3, `commit` wrote changed pages into the database file. Since step 8, it writes them into the log. The B-tree code did not have to change for this.

## Waiting for the disk

A read can go on in the background. `File::start_read` returns a `Completion` at once, and `Disk::wait` waits until one more read is finished. The pager keeps a list of the running reads, so many queries can wait for the same page.

The functions with `poll` in their name do not block. They return `Poll::Pending` if a page is missing, and the caller calls them again later:

```text
Rows::poll_next ──► Machine::run ──► Position::poll_advance ──► Pager::poll_page ──► File::start_read
                                     CurrentRecord::poll_column
```

Each of them keeps its place between two calls. Everything else calls `Pager::wait_for`, which repeats a `poll` function and waits in between. So the ordinary iterator of `Rows` uses the same code.

A file of the operating system still reads at once, so its queries never return `Pending`. `io::SimulatedDisk` reads in the background, with a clock that is only a number. The disk is also the source of all random numbers. So a simulation with the same seed always gives the same events. [Lesson 11](lessons/11-async-io-and-simulation.md) explains both.

## Many writers

A `VersionStore` is shared by all connections that were opened with `Database::open_shared`. It is the only thing that they share, and it can be used by many threads. Each connection still has its own pager.

```text
  thread 1             thread 2             thread 3
  Database             Database             Database
  Transaction          Transaction          Transaction        own changes
  Pager                Pager                Pager              own cache, own snapshot
     └────────────────────┼────────────────────┘
                     VersionStore                              one Mutex, one Condvar
```

`BEGIN CONCURRENT` gives a transaction a start time. It sees all commits up to this time, and its own changes. `COMMIT` fails with `Error::Conflict` if somebody else has changed one of the same rows since then.

A plain `BEGIN`, and each statement that changes tables or indexes, works with the B-trees directly. Meanwhile, others can read, but their `COMMIT` returns `Error::Locked`.

The rows of the store move into the B-trees when the row log is larger than 1 MB, before a transaction that works with the B-trees directly, and when the last connection closes. [Lesson 12](lessons/12-concurrent-writers.md) explains all of this.

## Files and locks

`io::Disk` opens the files that belong to one database:

| File | Content |
|------|---------|
| `file.db` | The pages as they were at the last checkpoint |
| `file.db-wal` | The log, with every page that has changed since then |
| `file.db-shm` | Nothing. A writer locks this file, so there is only one at a time. While SQLite has the database open, it keeps a list of the frames there |
| `file.db-log` | The row log, with every row that is in the version store and not in the pages yet. It is empty or missing if no store is open |
| `file.db-lock` | Nothing. The connections of a version store lock this file, so there is only one store at a time |
| `file.db-journal` | Old pages of a transaction that SQLite did not finish. We only look whether it is there |
| a temporary file | Sorted runs of a query that does not fit into memory. It has a random name in the directory for temporary files, and disappears with the query |

A reader has a shared lock on `file.db`. A writer also has the lock on `file.db-shm`. A checkpoint needs both files for itself, because it changes the database file, and empties the log at the end. The first commit to a database with a rollback journal also needs both, because SQLite does not notice a new log while it reads. [Lesson 8](lessons/08-transactions-and-recovery.md) explains why this is enough.

A connection keeps the log open between its transactions, but it has no lock then, so SQLite can delete the log. At the start of each transaction, liteRust compares the change counter in `file.db` with the newest one that it knows from the log. If the database is older, the log is still needed, and nobody has deleted it. Otherwise, liteRust looks for the log again. This works only if no SQLite had the log open when we read our newest commit, so liteRust also checks that `file.db-shm` is empty. [Lesson 12b](lessons/12b-faster-commits.md) explains this rule.

If there is a list, SQLite can write over old frames of the log while liteRust is reading, because it does not know about our readers. So after each page that `pager::wal` reads from the log, it compares the header of the log and the checksum of the page with those of the snapshot. If SQLite has started the log again, the database file has the page as the snapshot needs it, and the query goes on there. If only the checksum is wrong, the query ends with "database is locked". [Lesson 8](lessons/08-transactions-and-recovery.md#when-sqlite-starts-the-log-again) explains why this works, and the two cases in which the query ends with an error: a commit that SQLite did not finish, and Linux and macOS.

Each connection of a version store has a shared lock on `file.db-lock` as long as it is open, so nobody else can open a second store. The byte for the journal mode in the header is then 254, so SQLite and ordinary connections of liteRust do not read or write the file. But SQLite can still open and close it, and then it deletes `file.db-wal` and `file.db-shm`. For this reason, the store has a file of its own for its lock, and it locks `file.db-shm` too each time it changes the pages. [Lesson 12](lessons/12-concurrent-writers.md#a-lock-that-sqlite-cannot-delete) shows what happened without this.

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

/// One version of a row in the version store. It ends when the next one begins.
struct Version {
	begin: u64,
	change: Change,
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
	SorterInsert { cursor: usize, key: usize, key_count: usize, start: usize, count: usize },
	AggFinal { aggregate: &'static Aggregate, accumulator: usize, dest: usize },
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

### With a join, groups, and a sort

`SELECT city, count(*) FROM users JOIN visits ON ... GROUP BY city ORDER BY count(*)` has more stations:

1. The planner puts the loops into the order that costs the least.
2. The loops give each row to a sorter, because the rows of a city must come together.
3. A second loop reads the sorter. `AggStep` counts the rows of a city, and `AggFinal` ends each group.
4. The groups go to a second sorter, and a third loop shows its rows.

If an index already gives the right order, the planner leaves out a sorter. [Lesson 10](lessons/10-sort-group-and-join.md) explains each station.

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

### With a version store

The program is the same, but the steps from 4 on are different:

1. The new rows and index entries go into a map that belongs to the transaction. No page changes, and there is no lock.
2. At `COMMIT`, the store compares the changed rows with the versions of the others. If somebody was faster, the changes are gone.
3. The changes become new versions, and go into the queue for the row log.
4. One of the waiting threads writes the whole queue, and waits for the disk once.
5. Later, all new rows go into the B-trees in one commit, as in steps 4 to 6 above.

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
| `sorter` | `core/vdbe/sorter.rs` | 1,953 |
| `compile` | `core/translate/` | many files |
| `compile::plan` | `core/translate/optimizer/` | many files |
| `io` | `core/io/` | many files |
| `io::SimulatedDisk` | `testing/simulator/`, `core/io/memory_yield.rs` | many files |
| `mvcc` | `core/mvcc/database/mod.rs` | 11,794 |
| `mvcc::cursor` | `core/mvcc/cursor.rs` | 2,666 |
| `mvcc::log` | `core/mvcc/persistent_storage/logical_log.rs` | 8,210 |

To check a size, clone Turso, check out that commit, and run `wc -l` on the file.

## Differences from Turso

- **I/O.** In Turso, storage functions return `IOResult`, which is either `Done(value)` or `IO(completion)`. The caller waits and calls again, so each function must save its progress in a state machine. liteRust does this only for the scan of a table, with `Poll` from the standard library. Everything else blocks, because the algorithms are easier to read that way.
- **Balancing.** Turso has a fast path, `balance_quick`, for rows appended at the end of a table. liteRust starts with the general algorithm only.
- **Concurrency.** Turso shares the index of the log between its connections. In liteRust, each connection builds its own index from the log file, so many processes work without extra code. This is slower when the log is long.
- **MVCC.** In Turso, `PRAGMA journal_mode = mvcc` is a property of the database, and `CREATE TABLE` also works in a concurrent transaction. In liteRust, the program chooses it when it opens the file, and a change of the schema needs the database for itself.
