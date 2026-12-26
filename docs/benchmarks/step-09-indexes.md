# Benchmark of step 9. Indexes

[All benchmarks](README.md) | Next: [step 9b, make it faster](step-09b-performance.md)

An index makes one search in 50,000 rows about 400 times faster, and it doubles the time of an `INSERT`. SQLite is faster than liteRust in every row of the tables below, usually 2 to 8 times.

These numbers show how the parts of a database behave. They do not make liteRust a competitor of SQLite.

## Run it

```console
git switch --detach origin/step-09-indexes
cargo bench
```

The program is [benches/indexes.rs](../../benches/indexes.rs). It needs about three minutes, and it prints the tables of this page. With the newest code, `cargo bench --bench indexes` prints the same tables with other numbers. This page keeps those of step 9.

## How it measures

- The table is the one from [lesson 9](../lessons/09-indexes-and-the-planner.md): 50,000 people, each with a name and a note of 68 characters.
- Both engines are optimized builds. They work on copies of the same file, with pages of 4,096 bytes and a cache of about 2 MB. SQLite otherwise has its default settings. Both wait for the disk at each commit.
- Both engines get each query as text and compile it again, because liteRust has no prepared statements. A real program would prepare a query once in SQLite, and then SQLite would be faster still.
- Each task runs in 7 rounds, and the engines take turns. A table shows the median of the rounds, with the fastest and the slowest round in parentheses.
- The program compares the rows of the two engines after each round. It stops if they are different, so nobody wins with a wrong answer.
- "Pages" counts how often liteRust uses a page for one query, also if the page is already in the cache.

The numbers are from 2026-12-26: Windows 11, Intel Core i5-11400H with 6 cores, Rust 1.100.1, SQLite from `rusqlite` 0.44. Other programs were running at the same time and used about a third of the processor.

## Searches

The time is for one query.

| Search in 50,000 rows | Pages | liteRust | SQLite |
|---|---|---|---|
| One name, no index | 1357 | 65.8 ms (47.1 to 76.6) | 10.4 ms (7.0 to 11.2) |
| One name, index | 7 | 162.2 µs (150.2 to 174.1) | 25.8 µs (21.6 to 29.8) |
| One id | 4 | 124.5 µs (119.3 to 127.3) | 16.9 µs (14.1 to 22.6) |
| One name, index, `BEGIN` | 7 | 47.9 µs (38.1 to 75.9) | 18.7 µs (15.0 to 19.3) |
| One id, `BEGIN` | 4 | 26.0 µs (24.1 to 28.2) | 10.6 µs (9.7 to 11.6) |
| 500 names, no index | 1357 | 79.2 ms (68.8 to 86.8) | 10.7 ms (9.0 to 12.4) |
| 500 names, index | 1506 | 7.2 ms (6.5 to 8.3) | 3.6 ms (3.0 to 4.2) |
| 40,000 names, no index | 1357 | 84.1 ms (74.3 to 94.1) | 16.8 ms (15.4 to 18.3) |
| 40,000 names, index | 120217 | 373.2 ms (349.8 to 575.8) | 154.3 ms (132.1 to 249.5) |

**The index saves 99.8% of the time for one name.** It goes from 65.8 ms to 0.16 ms, because the search uses 7 pages and not 1,357.

**After that, the pages are no longer the problem.** In a transaction, the same query needs only 48 µs. The 7 pages are the same, but the locks and the checks for a log or a journal happen only once, at the start of the transaction. So about 70% of a short query is this preparation.

**An index can also make a query slower.** For 40,000 of the 50,000 names, the way through the index takes more than 4 times as long as a scan. In SQLite, it is 9 times. Both planners still choose the index, because without better numbers they expect that one limit leaves a quarter of the rows. For the row "no index", the program uses a file without the index.

**Pages are not time.** With an index, 500 names use more pages than a scan, but the query is 11 times faster. A scan has to decode all 50,000 rows. The search decodes 500 of them, and it visits many of its pages again and again in the cache.

## Changes

`INSERT INTO people SELECT * FROM old WHERE id > 0` copies 50,000 rows in one transaction. The time is for one row and contains its part of the commit. The last two rows of this table are noisy, so here are the medians of two complete runs:

| Insert 50,000 rows | liteRust, run 1 | liteRust, run 2 | SQLite, run 1 | SQLite, run 2 |
|---|---|---|---|---|
| 0 indexes | 15.8 µs | 15.1 µs | 4.3 µs | 4.2 µs |
| 1 index | 30.1 µs | 29.3 µs | 9.4 µs | 6.4 µs |
| 2 indexes | 54.6 µs | 33.2 µs | 22.6 µs | 9.8 µs |
| 3 indexes | 70.0 µs | 116.9 µs | 47.9 µs | 76.9 µs |
| `CREATE INDEX`, whole table | 1,185 ms | 1,791 ms | 75 ms | 133 ms |

**The first index doubles the time of an `INSERT`** in liteRust, from about 15 to 30 µs. Each index is one more tree with its own search.

**More indexes cost more, but these runs do not say how much.** For two and three indexes, the two runs are too different for an exact number.

**`CREATE INDEX` is the weakest point of liteRust.** It is more than 13 times slower than SQLite. The disk is not the reason: every page is read only once, and in another test, each row took about 20 to 30 µs for tables from 12,500 to 100,000 rows. The processor is busy with 50,000 separate searches from the root. SQLite sorts all entries first and then appends them. [Step 10](../lessons/10-sort-group-and-join.md) builds the sorter that this needs.

## How far you can trust the numbers

- The medians of the searches changed by up to 36% between the two runs. The order of the rows and all conclusions above stayed the same.
- Everything is in the cache of the operating system. After a restart of the computer, a scan would also wait for the disk.
- The test uses one connection and one table. It says nothing about many users at the same time.
