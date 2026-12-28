# Plan

The goal is to understand how SQLite and [Turso](https://github.com/tursodatabase/turso) work by building a small version of them in Rust.

liteRust reads and writes the real SQLite file format. That choice gives every step a strict judge, because the real SQLite can open our files and tell us whether they are correct.

## How each step works

1. Build one layer.
2. Write its lesson in `docs/lessons/`.
3. Test it. Every step from step 1 onward has unit tests, a comparison against real SQLite, and a run of the actual program.
4. Commit it on a branch of its own, such as `step-04-btree-writer`, and open a pull request into the branch of the step before.
5. Stop and wait. The next step starts after the pull request is reviewed and permission is given.
6. After the merge, tag the step as `step-NN`.

Steps 0 and 1 went directly to `main`, before this rule existed. Step 2 is on the branch `developer`.

The tags let you study one step at a time. For example, `git diff step-03 step-04` shows everything that step 4 added.

## The steps

The project has three parts. You can stop after any step and still have something that works.

| Step | You build | You learn | Needs |
|------|-----------|-----------|-------|
| 0 | Plan, architecture, lab script | The whole picture | none |
| **Part A** | **A working database** | | |
| 1 | File header, varints, records | How a row becomes bytes | 0 |
| 2 | B-tree reader | How to find one row among millions | 1 |
| 3 | Pager, page cache, free pages | How a file larger than memory is used | 2 |
| 4 | B-tree writer | How a tree stays balanced | 3 |
| 5 | Lexer and parser | How SQL text becomes a tree | 0 |
| 6 | Bytecode machine and `SELECT` | How a query becomes a program | 2, 5 |
| 7 | `CREATE`, `INSERT`, `UPDATE`, `DELETE` | How SQL changes the file | 4, 6 |
| 8 | Transactions and the write-ahead log | How data survives a crash | 7 |
| **Part B** | **Faster and richer queries** | | |
| 9 | Indexes and the query planner | How a database chooses a plan | 7 |
| 10 | `ORDER BY`, `GROUP BY`, joins | How rows are sorted, grouped, and combined | 6 |
| **Part C** | **What makes Turso different** | | |
| 11 | Async I/O and a simulator | How one thread can wait for many reads | 8 |
| 12 | Concurrent writers with MVCC | How two transactions write at the same time | 8 |

## Step details

### Step 1. Bytes on disk

- **Build.** The Cargo project, the error type, varint encoding, the record format, the 100-byte database header, and the page header.
- **Algorithms.** Big-endian base-128 varints of 1 to 9 bytes. Serial types, which store the type and the length of a value in one number.
- **Commands.** `literust info file.db` and `literust record <hex bytes>`
- **Done when.** Our header values match the `PRAGMA` output of real SQLite, and records written by SQLite decode to the same values.

### Step 2. Read a B-tree

- **Build.** Cell parsing, a cursor that remembers its path from the root, overflow pages, and the `sqlite_schema` table.
- **Algorithms.** Binary search inside a page, descent from root to leaf, in-order traversal with a stack.
- **Commands.** `literust tables file.db`, `literust dump file.db users`, and `literust find file.db users 42`
- **Limits.** We refuse UTF-16 databases, text that is not valid UTF-8, and databases with changes in a `-wal` or `-journal` file. `dump` shows the stored values and not the result of a `SELECT`. For example, an `INTEGER PRIMARY KEY` is `NULL`, and rows from before an `ALTER TABLE ... ADD COLUMN` are shorter.
- **Done when.** We print the same rows as SQLite for a table with several tree levels and for values larger than one page.

### Step 3. The pager

- **Build.** A `File` trait with a disk version and a memory version, a page cache, dirty page tracking, and allocation of free pages.
- **Algorithms.** SIEVE cache eviction, which Turso also uses. The freelist, a linked list of unused pages inside the file.
- **Command.** `literust create file.db`
- **Done when.** SQLite opens a database that we created and `PRAGMA integrity_check` returns `ok`. Eviction never loses a changed page.
- **Limits.** A crash during a commit can damage the file until step 8. The pager refuses to change a database that uses a write-ahead log or `auto_vacuum`.

### Step 4. Write a B-tree

- **Build.** Cell insertion, page splits, a growing root, deletion, and page merges.
- **Algorithms.** B-tree balancing across sibling pages. Page defragmentation.
- **Done when.** Thousands of random inserts and deletes give the same content as Rust's `BTreeMap`, and `PRAGMA integrity_check` returns `ok`. A failing test prints its random seed, so that you can repeat it.
- **Limits.** Only table trees can change. Index trees follow in step 9. There is no shortcut for appends, so a table with growing rowids needs about 13% more leaves than in SQLite.

### Step 5. Parse SQL

- **Build.** A lexer, an abstract syntax tree (AST), and a parser for the statements that later steps need.
- **Algorithms.** Recursive descent for statements. Pratt parsing for expressions with operator precedence.
- **Limit.** Valid SQL that no later step needs, such as subqueries, outer joins, and parameters, gives the error "not supported". An expression can have 100 levels.
- **Command.** `literust parse "SELECT 1 + 2 * 3"`
- **Done when.** We print an expression with explicit parentheses, SQLite evaluates it, and the result equals the original expression.

### Step 6. The bytecode machine

- **Build.** Instructions, registers, a compiler for `SELECT ... FROM ... WHERE ... LIMIT`, `EXPLAIN`, and an interactive shell.
- **Algorithms.** One-pass code generation with jump targets that are filled in later. Three-valued logic for `NULL`.
- **Command.** `literust file.db`
- **Done when.** Generated queries return the same rows in liteRust and in SQLite.

### Step 7. Change data with SQL

- **Build.** `CREATE TABLE`, `INSERT`, `UPDATE`, `DELETE`, and column type affinity.
- **Algorithms.** Rowid selection. Two-pass updates, which prevent a scan from meeting its own changes (the Halloween problem).
- **Limit.** We write only to databases with schema format 4, because older formats cannot store the 0-byte types for 0 and 1.
- **Done when.** One SQL script runs in both engines, and SQLite reads the same data from both files.
- **Known gap.** A crash in the middle of a write can corrupt the file. The lesson shows that failure, and step 8 fixes it.

### Step 8. Transactions and recovery

- **Build.** `BEGIN`, `COMMIT`, `ROLLBACK`, the write-ahead log (WAL), recovery, and checkpoints.
- **Algorithms.** Log first, database later. Cumulative checksums that detect a torn write. Snapshots for readers.
- **Done when.** A test stops the disk at every possible write. After each stop, the reopened database holds the state before the commit or the state after it, and nothing in between. SQLite can also read our WAL file.

### Step 9. Indexes and the planner

- **Build.** `CREATE INDEX`, `UNIQUE`, index B-trees, index maintenance on writes, `ANALYZE`, and `EXPLAIN QUERY PLAN`.
- **Algorithms.** Multi-column key comparison, range scans, and cost estimates that choose between a scan and a search.
- **Done when.** Results do not change when an index exists, and the page read count drops.

### Step 9b. Make it faster

- **Build.** Nothing new for a user. The same queries need less time.
- **Algorithms.** Measure, profile, change one thing, and measure again. Lazy decoding of records, and comparisons without copies.
- **Done when.** The tests still pass, and each change that stays has a measured effect.

### Step 10. Sort, group, and join

- **Build.** `ORDER BY`, aggregates, `GROUP BY`, and inner joins.
- **Algorithms.** External merge sort for data that does not fit in memory. Sort-based grouping. Nested-loop joins.
- **Done when.** Generated queries return the same rows in liteRust and in SQLite.

### Step 11. Async I/O and simulation

- **Build.** A table scan that returns "waiting for I/O" instead of blocking, and a fake disk that controls the order of events.
- **Algorithms.** Hand-written state machines, as in Turso's `IOResult`. Deterministic simulation from a seed.
- **Done when.** Many scans progress on one thread, and one seed always produces the same order of events.

### Step 12. Concurrent writers

- **Build.** An in-memory store that keeps several versions of each row, and `BEGIN CONCURRENT`.
- **Algorithms.** Multi-version concurrency control (MVCC) with begin and end timestamps, based on the Hekaton design that Turso follows. Snapshot isolation with conflict detection at commit.
- **Done when.** Two transactions that change different rows both commit. Two transactions that change the same row do not.

### Step 12b. Faster commits

- **Build.** Nothing new for a user. A commit with one writer needs less time, because the log stays open.
- **Algorithms.** A proof that nobody has deleted the open log, with the change counter of the database file.
- **Done when.** A commit does not look for the log again, and random tests with real SQLite on the same files lose no change.

## Decisions

| Decision | Reason | Cost |
|----------|--------|------|
| Use the real SQLite file format | Real SQLite can check our work | The format has old details that we must follow |
| No runtime dependencies | You can read every line that runs | We write our own cache, parser, and shell |
| `rusqlite` as a test dependency | It puts real SQLite inside `cargo test` | The first test build compiles SQLite |
| Blocking I/O until step 11 | The algorithms are easier to read without state machines | Step 11 converts only the table scan |
| One crate | It is a prototype | None at this size |

## Out of scope

liteRust does not include views, triggers, foreign keys, window functions, JSON, full-text search, vectors, encryption, a C API, language bindings, replication, or the Postgres frontend. It supports UTF-8 databases. Many processes can read one, and one of them can write.
