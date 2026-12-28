# liteRust

liteRust is a small SQL database written in Rust to learn how SQLite and [Turso](https://github.com/tursodatabase/turso) work. It uses the real SQLite file format, so real SQLite can check every result.

It is a learning project. Do not store important data in it, and do not change your own databases with it. Do not use a file with liteRust and SQLite at the same time.

## Start here

1. Read [PLAN.md](PLAN.md) for the steps.
2. Read [Lesson 0](docs/lessons/00-big-picture.md) and run its lab with `python labs/lesson00_peek.py`.
3. Use [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) as the map of the design and of the Turso source.

## Use it

You need Rust 1.89 or later. The tests also need a C compiler, because they build real SQLite.

```console
cargo run -- file.db
cargo run -- create file.db
cargo run -- info file.db
cargo run -- tables file.db
cargo run -- dump file.db users
cargo run -- find file.db users 42
cargo run -- log file.db
cargo run -- record 04 00 17 01 67 72 61 63 65 55
cargo run -- parse "SELECT 1 + 2 * 3"
cargo run --example scans
cargo run --release --example bank
cargo test
cargo bench
```

- With only a file name, liteRust starts a shell for SQL, such as `SELECT` with joins and groups, `INSERT`, `CREATE INDEX`, and `BEGIN`. `.help` lists its commands. `EXPLAIN` shows the program of a statement, `EXPLAIN QUERY PLAN` shows which index it uses, and `.stats on` counts the pages that it reads.
- `create` makes a new, empty database. It never overwrites a file.
- `info` shows the header of a SQLite database.
- `tables` lists the tables and indexes, with the size of their trees.
- `dump` prints the stored values of every row in a table, or of every entry in an index.
- `find` searches for one rowid and shows the pages that it visits.
- `log` lists the pages in the write-ahead log. The log is usually empty when no program uses the database.
- `record` decodes the bytes of one row.
- `parse` shows how liteRust understands SQL, with parentheses around every operator.
- `cargo run --example scans` runs three queries at the same time on one thread, with a simulated slow disk.
- `cargo run --release --example bank` lets 8 threads move coins between accounts at the same time. A database accepts many writers if each connection comes from `Database::open_shared`.
- `cargo bench` compares the speed with SQLite. The [benchmarks](docs/benchmarks/README.md) have one page for each measured step, and a table that shows the progress.

## Progress

| Step | Topic | Status |
|------|-------|--------|
| 0 | [Plan and big picture](docs/lessons/00-big-picture.md) | Done |
| 1 | [Bytes on disk](docs/lessons/01-bytes-on-disk.md) | Done |
| 2 | [Read a B-tree](docs/lessons/02-read-a-b-tree.md) | Done |
| 3 | [The pager](docs/lessons/03-the-pager.md) | Done |
| 4 | [Write a B-tree](docs/lessons/04-write-a-b-tree.md) | Done |
| 5 | [Parse SQL](docs/lessons/05-parse-sql.md) | Done |
| 6 | [The bytecode machine](docs/lessons/06-the-bytecode-machine.md) | Done |
| 7 | [Change data with SQL](docs/lessons/07-change-data-with-sql.md) | Done |
| 8 | [Transactions and recovery](docs/lessons/08-transactions-and-recovery.md) | Done |
| 9 | [Indexes and the planner](docs/lessons/09-indexes-and-the-planner.md) | Done |
| 9b | [Make it faster](docs/lessons/09b-make-it-faster.md) | Done |
| 10 | [Sort, group, and join](docs/lessons/10-sort-group-and-join.md) | Done |
| 11 | [Async I/O and simulation](docs/lessons/11-async-io-and-simulation.md) | Done |
| 12 | [Concurrent writers](docs/lessons/12-concurrent-writers.md) | Done |
| 12b | [Faster commits](docs/lessons/12b-faster-commits.md) | Done |

Each step on `main` has a git tag, such as `step-00`.

## Credits

The design follows [SQLite](https://www.sqlite.org/) and Turso. The code in this repository is written from scratch.
