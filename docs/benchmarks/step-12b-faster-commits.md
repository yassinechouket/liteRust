# Benchmark of step 12b. Faster commits

[All benchmarks](README.md) | Before: [step 12, concurrent writers](step-12-concurrent-writers.md)

With one writer, liteRust now makes about 570 commits per second instead of 370. This is 1.6 times as many. SQLite makes about 720. A short query outside of a transaction needs only half of the time.

[Lesson 12b](../lessons/12b-faster-commits.md) explains the change: a connection keeps its log open, and proves at the start of each transaction that nobody has deleted it.

## Run it

```console
cargo bench --bench writers
```

This is the program of [step 12](step-12-concurrent-writers.md#how-it-measures). Look at the column "liteRust, one writer". To see the numbers from before, run it in the old code too:

```console
git worktree add ../literust-step-12 origin/step-12-concurrent-writers
cd ../literust-step-12
cargo bench --bench writers
```

## Before and after

For this table, I put the code of steps 12 and 12b into one program, together with SQLite and a part without any database. They take turns, 11 rounds of 400 ms. Each transaction is `BEGIN IMMEDIATE; UPDATE rows SET n = n + 1 WHERE id = 42; COMMIT`, each time with another id, in a table with 10,000 rows. SQLite runs with `synchronous = full`. After each round, SQLite opens the file, and the sum of all rows must be the number of commits.

| One thread | Per second | Time for one |
|---|---|---|
| Append 8,240 bytes and sync, without a database | 810 (583 to 884) | 1.24 ms |
| SQLite, commit | 720 (487 to 803) | 1.39 ms |
| liteRust, step 12, commit | 369 (151 to 418) | 2.71 ms |
| liteRust, step 12b, commit | 574 (500 to 710) | 1.74 ms |
| liteRust, step 12, `ROLLBACK` instead of `COMMIT` | 2,449 (1,770 to 3,546) | 0.41 ms |
| liteRust, step 12b, `ROLLBACK` instead of `COMMIT` | 4,404 (1,097 to 5,622) | 0.23 ms |
| liteRust, step 12, read one row by its id | 6,336 (5,060 to 7,241) | 0.16 ms |
| liteRust, step 12b, read one row by its id | 13,345 (8,369 to 15,044) | 0.075 ms |

**The disk is the limit for everybody.** A program without a database makes 810 syncs per second, so no database can make more commits than that, one after the other. SQLite gets close to it.

**A commit of liteRust is 1.0 ms shorter.** In step 12, a transaction looked for the log three times by its name. The first time costs 0.63 ms, because the last commit has just changed the file. The other two cost 0.1 ms or more each. The [next table](#where-the-time-went) has these numbers. Now a transaction does not look for the log at all, unless somebody has emptied or deleted it.

**A short query needs half of the time.** Each query outside of a transaction is a small transaction of its own, so it opened the log too. The log did not change here, so this was cheaper than after a commit.

**What is still missing.** liteRust needs 0.35 ms more than SQLite for each commit. About 0.2 ms of this is the start of the transaction, as the row with `ROLLBACK` shows. There we open the `-shm` file for the lock, and look for a `-journal` file. [Lesson 12b](../lessons/12b-faster-commits.md#what-stays-as-it-was) explains why this stays.

## Where the time went

A program without a database appends 8,240 bytes to a file, which is as much as two pages with their frame headers. It waits for the disk, and then does one of the other things in the table. The numbers are the median, with the middle half in parentheses:

| Call | Time |
|---|---|
| Append 8,240 bytes | 25 µs (20 to 34) |
| Wait for the disk (`sync`) | 1,262 µs (1,198 to 1,336) |
| Then open the same file by its name, and close it | 629 µs (516 to 785) |
| Or only ask how large the file with this name is | 507 µs (420 to 650) |
| Open it a second time, and close it | 100 µs (84 to 119) |
| Open another file that has not changed, and close it | 169 µs (144 to 203) |
| Look for a file that does not exist | 42 µs (36 to 49) |
| Read 32 bytes from the file that is already open | 14 µs (12 to 18) |

**The name is expensive, and not the opening.** To ask for the size of the changed file by its name takes almost as long as to open it. A second look at the same name is cheap again, until the next change. I do not know which part of Windows needs this time. A virus scanner that checks each changed file would explain it.

**On Linux, there is much less to win.** I did not measure it. But nothing there should make a changed file expensive, and to open a file usually takes only a few microseconds.

## With many threads

This is the whole benchmark of step 12 with the new code, in commits per second. First, each thread has its own rows, and finds them by id:

| Threads | SQLite | liteRust, one writer | liteRust, many writers |
|---|---|---|---|
| 1 | 747 (82 to 785) | 549 (101 to 605) | 685 (676 to 722) |
| 4 | 749 (669 to 772) | 559 (481 to 603) | 1658 (1582 to 1700) |
| 8 | 749 (586 to 786) | 563 (465 to 570) | 3135 (2948 to 3166) |
| 16 | 748 (643 to 779) | 588 (527 to 615) | 5725 (5652 to 6293) |

**One writer is much closer to SQLite now.** In step 12, it made 52 to 56% as many commits as SQLite in the same run. Now it makes 73 to 79%. The number of threads does not matter, because only one of them can write at a time.

**With 4 threads or more, the version store is still far ahead.** Its commits share a sync, and one writer cannot do this.

If each transaction searches the whole table, the search needs most of the time, so the log matters less:

| Threads | SQLite | liteRust, one writer | liteRust, many writers |
|---|---|---|---|
| 1 | 484 (351 to 549) | 146 (136 to 155) | 144 (135 to 158) |
| 4 | 501 (365 to 524) | 155 (109 to 169) | 536 (393 to 588) |
| 8 | 501 (349 to 529) | 147 (26 to 158) | 755 (442 to 1001) |
| 16 | 497 (475 to 521) | 147 (80 to 152) | 932 (754 to 1119) |

And here, 8 threads choose from only a few rows:

| Rows | SQLite | liteRust, one writer | liteRust, many writers |
|---|---|---|---|
| 1 | 740 (574 to 811) | 556 (503 to 622) | 688 (667 to 735) |
| 10 | 773 (436 to 821) | 550 (498 to 625) | 2086 (1382 to 2128) |
| 100 | 757 (617 to 788) | 547 (423 to 619) | 2868 (1533 to 3165) |
| 1000 | 747 (714 to 828) | 575 (507 to 585) | 3139 (3072 to 3242) |

If all threads want the same row, one writer now makes 556 commits per second, and SQLite makes 740. In step 12, it was 453 against 805.

## Did other queries get slower?

The change adds a short read to the start of each transaction, but nothing inside of it. To check this, I put both versions into one program. It searches 25 rows by id with one version, then 25 with the other one, and repeats this 4,000 times. The table shows the median for one search, with the middle half in parentheses:

| Search in 50,000 rows | Step 12 | Step 12b |
|---|---|---|
| One id, in a transaction | 16.2 µs (14.5 to 24.2) | 16.2 µs (14.5 to 24.2) |
| One id | 156.6 µs (143.4 to 181.3) | 79.2 µs (71.5 to 90.2) |

Two more runs showed the same.

## How far you can trust the numbers

The numbers are from 2026-12-28: Windows 11, Intel Core i5-11400H with 6 cores, Rust 1.100.1, SQLite from `rusqlite` 0.44. The computer was plugged in.

- **The computer was busy.** While the programs ran, the processor was at 54% (median), and only one core of this was the benchmark. So the ranges are wide. But I ran the comparison three times, and the order was always the same:

	| Run | SQLite | Step 12 | Step 12b |
	|---|---|---|---|
	| 1 | 737 | 366 | 536 |
	| 2 | 763 | 361 | 602 |
	| 3, in the table above | 720 | 369 | 574 |

- **The tables with many threads show the fourth attempt.** In the first three, other programs used most of the processor (85 to 100% in total), so I threw the results away. In the fourth, it was at 56% (median), and the benchmark itself is a part of this. The version store has its own log, which was open all the time, so step 12b does not change its column.
- **Another computer can gain less.** The gain comes from the time that Windows needs to find a changed file. If your virus scanner is faster, or if you have none, there is less to save.
