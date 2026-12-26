# Benchmark of step 9b. Make it faster

[All benchmarks](README.md) | Before: [step 9, indexes](step-09-indexes.md) | Next: [step 10, sort, group, and join](step-10-sort-group-join.md)

An index makes one search in 50,000 rows more than 100 times faster, and it doubles the time of an `INSERT`. SQLite is faster than liteRust in every row of the tables below: about 3 times for scans, and 7 to 11 times for short queries outside of a transaction.

These numbers show how the parts of a database behave. They do not make liteRust a competitor of SQLite.

## Run it

```console
git switch --detach origin/step-09b-performance
cargo bench
```

The program is [benches/indexes.rs](../../benches/indexes.rs). It needs about three minutes, and it prints the main tables of this page. `cargo bench -- searches` and `cargo bench -- changes` run one half. With the newest code, `cargo bench --bench indexes` prints the same tables with other numbers. This page keeps those of step 9b.

## How it measures

- The table is the one from [lesson 9](../lessons/09-indexes-and-the-planner.md): 50,000 people, each with a name and a note of 68 characters.
- Both engines are optimized builds. They work on copies of the same file, with pages of 4,096 bytes and a cache of about 2 MB. SQLite otherwise has its default settings. Both wait for the disk at each commit.
- "Before" is the code of [step 9](../lessons/09-indexes-and-the-planner.md), and "after" is the code of [step 9b](../lessons/09b-make-it-faster.md). The same benchmark program measured both, one after the other.
- Both engines save a small change before the searches. So there is a log, as in a real program, and each query has to look into it.
- Both engines get each query as text and compile it again, because liteRust has no prepared statements. A real program would prepare a query once in SQLite, and then SQLite would be faster still.
- Each task runs in 7 rounds, and the engines take turns. A table shows the median of the rounds, with the fastest and the slowest round in parentheses.
- The program compares the rows of the two engines after each round. It stops if they are different, so nobody wins with a wrong answer.
- "Pages" counts how often liteRust uses a page for one query, also if the page is already in the cache.

The numbers are from 2026-12-26: Windows 11, Intel Core i5-11400H with 6 cores, Rust 1.100.1, SQLite from `rusqlite` 0.44. Other programs were running at the same time and used up to half of the processor.

## Searches

The time is for one query. The times of SQLite are from the run with the new code. In the other run, they were nearly the same.

| Search in 50,000 rows | Pages | liteRust, before | liteRust, after | SQLite |
|---|---|---|---|---|
| One name, no index | 1357 | 55.0 ms (40.7 to 67.8) | 21.6 ms (20.2 to 29.0) | 7.1 ms (6.4 to 9.2) |
| One name, index | 7 | 191.1 µs (181.9 to 210.8) | 172.4 µs (146.2 to 189.2) | 22.4 µs (18.2 to 27.8) |
| One id | 4 | 218.0 µs (163.0 to 297.5) | 150.3 µs (145.5 to 181.3) | 14.0 µs (11.8 to 18.2) |
| One name, index, `BEGIN` | 7 | 48.1 µs (44.6 to 51.3) | 37.9 µs (32.3 to 43.1) | 16.6 µs (15.5 to 18.1) |
| One id, `BEGIN` | 4 | 26.5 µs (23.8 to 30.5) | 25.4 µs (19.5 to 27.9) | 10.9 µs (7.8 to 11.5) |
| 500 names, no index | 1357 | 75.9 ms (70.8 to 81.0) | 44.5 ms (36.1 to 45.7) | 11.7 ms (10.7 to 12.9) |
| 500 names, index | 1506 | 4.6 ms (4.5 to 5.0) | 4.0 ms (3.5 to 4.2) | 3.8 ms (3.5 to 3.9) |
| 40,000 names, no index | 1357 | 74.4 ms (67.0 to 76.9) | 44.2 ms (33.1 to 49.8) | 16.7 ms (14.9 to 18.1) |
| 40,000 names, index | 120217 | 344.7 ms (334.8 to 358.1) | 290.5 ms (277.5 to 298.4) | 157.3 ms (151.2 to 170.0) |

**Scans gained most.** They need 40 to 60% less time, because a scan now decodes only the columns that the query reads.

**The index saves more than 99% of the time for one name.** It goes from 21.6 ms to 0.17 ms, because the search uses 7 pages and not 1,357.

**After that, the pages are no longer the problem.** In a transaction, the same query needs only 38 µs. The 7 pages are the same, but liteRust opens, locks, and checks the files only once, at the start of the transaction. So almost 80% of a short query is this preparation. SQLite keeps its files open. The new code changes nothing here: "One id" looks faster, but its ranges overlap, and the more exact comparison below shows no difference for short queries.

**An index can also make a query slower.** For 40,000 of the 50,000 names, the way through the index takes 6 to 7 times as long as a scan. In SQLite, it is 9 times. Both planners still choose the index, because without better numbers they expect that one limit leaves a quarter of the rows. For the row "no index", the program uses a file without the index.

**Pages are not time.** With an index, 500 names use more pages than a scan, but the query is 11 times faster. A scan has to look at all 50,000 rows. The search looks at 500 of them, and it visits many of its pages again and again in the cache.

## Changes

`INSERT INTO people SELECT * FROM old WHERE id > 0` copies 50,000 rows in one transaction. The time is for one row and contains its part of the commit.

| Insert 50,000 rows | liteRust, before | liteRust, after | SQLite |
|---|---|---|---|
| 0 indexes | 13.4 µs (9.3 to 14.7) | 8.2 µs (7.7 to 11.5) | 3.2 µs (1.3 to 4.3) |
| 1 index | 27.4 µs (24.9 to 30.0) | 19.3 µs (17.5 to 20.7) | 5.8 µs (3.4 to 6.5) |
| 2 indexes | 44.2 µs (43.2 to 47.6) | 29.6 µs (27.9 to 30.8) | 12.0 µs (7.6 to 12.9) |
| 3 indexes | 67.4 µs (65.7 to 85.5) | 43.8 µs (40.4 to 46.1) | 42.7 µs (34.5 to 61.8) |
| `CREATE INDEX`, whole table | 1,000 ms (704 to 1,142) | 520 ms (421 to 602) | 75 ms (39 to 801) |

**The first index more than doubles the time of an `INSERT`** in liteRust, from about 8 to 19 µs. Each index is one more tree with its own search. The new code compares keys without decoding them, so each search is cheaper than before.

**With three indexes, liteRust is almost as fast as SQLite.** This says more about the third index than about liteRust. It is on the longest column, so its pages probably do not fit into the cache any more, and both engines wait for the files.

**`CREATE INDEX` is still the weakest point of liteRust.** It now needs half of the time, but SQLite is about 7 times faster. The processor is busy with 50,000 separate searches from the root, and with pages that are split. SQLite sorts all entries first and then appends them. [Step 10](../lessons/10-sort-group-and-join.md) builds the sorter that this needs.

## What each change saved

Step 9b has three changes. Another small program measured the code after each of them. The four versions ran in turns, 7 times each. In each run, this program takes the fastest of several rounds. The scans are inside of a transaction. So its numbers are lower than those above, and they change less.

| Task | Before | 1. Decode on request | 2. No useless errors | 3. Use memory again |
|---|---|---|---|---|
| One name, scan | 31.5 ms (30 to 33) | 19.2 ms (18 to 20) | 17.1 ms (17 to 18) | 12.3 ms (12 to 13) |
| All columns of all rows | 47.9 ms (45 to 54) | 38.3 ms (37 to 42) | 34.2 ms (32 to 35) | 27.6 ms (27 to 30) |
| 40,000 names, index | 374 ms (356 to 386) | 354 ms (342 to 362) | 314 ms (274 to 326) | 267 ms (257 to 269) |
| `CREATE INDEX` | 698 ms (605 to 820) | 508 ms (489 to 600) | 455 ms (414 to 514) | 462 ms (389 to 496) |
| One name, index | 123 µs (116 to 139) | 122 µs (119 to 129) | 124 µs (121 to 125) | 124 µs (116 to 128) |
| One name, index, `BEGIN` | 28 µs (26 to 30) | 25 µs (24 to 26) | 24 µs (22 to 25) | 25 µs (23 to 25) |

[Lesson 9b](../lessons/09b-make-it-faster.md) explains the changes, and two ideas that did not work.

## Where the time of a short query goes

These parts are from the code before step 9b, for one name with an index. The new code does not change the files or the compiler.

| Part | Time |
|---|---|
| Open, lock, and check the files | about 95 µs |
| Search in the index, and read the row | 23 to 35 µs |
| Compile, including the list of tables | about 10 µs |
| Only the list of tables | 1.8 µs |

One reason is the price of a file on this Windows computer: opening and closing it takes 39 µs, and looking for a file that does not exist takes 15 µs.

## How far you can trust the numbers

- The computer was not quiet. Compare numbers only within one table, and look at the ranges.
- With `CREATE INDEX` in SQLite, one round took 801 ms and the median was 75 ms. The slow round was probably the disk or another program.
- Everything is in the cache of the operating system. After a restart of the computer, a scan would also wait for the disk.
- The test uses one connection and one table. It says nothing about many users at the same time.
