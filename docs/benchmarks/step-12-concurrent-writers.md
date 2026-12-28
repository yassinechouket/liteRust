# Benchmark of step 12. Concurrent writers

[All benchmarks](README.md) | Before: [step 11, async I/O](step-11-async-io.md) | Next: [step 12b, faster commits](step-12b-faster-commits.md)

With 16 threads that change different rows, liteRust now makes about 6,400 commits per second, and each one is safe on the disk. SQLite makes about 820, with one thread as well as with 16. If only one thread writes, SQLite is still a little faster.

## Run it

```console
cargo bench --bench writers
```

The program is [benches/writers.rs](../../benches/writers.rs). It needs about three minutes.

## How it measures

There is one table with 10,000 rows. Each thread has its own connection. It adds 1 to a row, commits, and takes the next row, until half a second is over. There are three ways to do this:

| Way | How a transaction starts | Who can write |
|---|---|---|
| SQLite | `BEGIN IMMEDIATE`, with a write-ahead log | One connection. The others wait |
| liteRust, one writer | `BEGIN IMMEDIATE`, with a write-ahead log | One connection. The others wait |
| liteRust, many writers | `BEGIN CONCURRENT`, with a version store | All of them |

If the database is locked, a thread sleeps for 1 ms and tries again, then for 2 ms, then for 5 ms, and so on, up to 100 ms. These are the numbers that SQLite uses if you set a timeout. After a conflict, the thread tries the same change again at once.

SQLite runs with `synchronous = full`, because liteRust also waits for the disk at each commit. With `synchronous = normal`, SQLite does not wait, and a power cut can take the last commits away.

There are 7 rounds. Each round goes through all rows of all tables, and the three ways take turns. Before each measurement, the program tests the disk with 20 syncs, and waits if it is [slow at the moment](#the-ssd-needs-breaks). A table shows the median of the rounds in commits per second, with the slowest and the fastest round in parentheses. **Here, a higher number is better.** After each measurement, SQLite opens the file and adds up all rows. The sum must be the number of commits, so no change is lost.

The numbers are from 2026-12-28: Windows 11, Intel Core i5-11400H with 6 cores, Rust 1.100.1, SQLite from `rusqlite` 0.44. The computer was plugged in. Other programs used 27 to 29% of the processor. I ran the whole program twice. The tables show the first run, and the medians of the second one differ by at most 13%.

## Different rows

Each thread has its own rows, so there are no conflicts. The statement is `UPDATE rows SET n = n + 1 WHERE id = 42`.

| Threads | SQLite | liteRust, one writer | liteRust, many writers |
|---|---|---|---|
| 1 | 827 (810 to 867) | 454 (414 to 483) | 746 (729 to 767) |
| 4 | 818 (343 to 838) | 457 (131 to 505) | 1650 (1592 to 1700) |
| 8 | 814 (763 to 830) | 455 (403 to 469) | 3300 (2964 to 3362) |
| 16 | 822 (768 to 826) | 431 (413 to 459) | 6431 (6217 to 6723) |

**The disk is the limit for one thread.** A small program without a database that appends 40 bytes to a file and waits for the disk can do this about 900 times per second. SQLite with one thread is close to that. No database can make more commits one after the other on this SSD.

**More commits than that are only possible if they share a sync.** With 16 threads, at least seven commits share each one on average. While one thread waits for the disk, the others put their rows into the queue, and the next sync takes all of them. This is the [group commit](../lessons/12-concurrent-writers.md#group-commit) of lesson 12.

**More threads do not help SQLite, but they do not hurt it either.** Only one thread can write at a time, and one thread is enough to keep the disk busy.

**But the threads of SQLite do not get equal shares.** The thread that has just made a commit is awake, so it usually gets the lock again. The others sleep up to 100 ms, and find the database locked when they wake up. In a separate test, 16 threads tried to write for two seconds. In one round, one thread of SQLite made 1,686 commits, and each of the 15 others made one. In all six rounds, at least 12 threads made only one commit. With the version store, each thread made 777 or 778 commits in the same round, and nobody waited longer than 6 ms.

**liteRust with one writer is about half as fast as SQLite.** One reason is easy to see: it opens the log for each commit, and closes it again. In another test, a program without a database made 840 syncs per second, and only 540 if it opened and closed the file each time. The version store keeps its log open. So this would be a good next improvement, and [step 12b](step-12b-faster-commits.md) makes it.

## A search through the whole table

Now each statement is `UPDATE rows SET n = n + 1 WHERE name = 'row 42'`. There is no index for `name`, so each transaction reads all 10,000 rows.

| Threads | SQLite | liteRust, one writer | liteRust, many writers |
|---|---|---|---|
| 1 | 560 (507 to 588) | 152 (96 to 173) | 161 (153 to 175) |
| 4 | 564 (469 to 580) | 150 (121 to 159) | 628 (606 to 648) |
| 8 | 550 (520 to 598) | 158 (145 to 171) | 1143 (994 to 1176) |
| 16 | 552 (187 to 571) | 162 (149 to 171) | 1471 (1272 to 1487) |

**For one thread, SQLite is more than three times as fast.** Now the search needs most of the time, and SQLite [scans faster](step-09b-performance.md).

**The version store makes up for this with more threads.** All threads can search at the same time, on different cores. SQLite searches while it has the lock, so the others cannot even begin. From 4 threads on, the version store is faster, although each single search is slower.

**From 8 threads on, the processor is the limit.** It has 6 cores, and other programs needed some of them. So 16 threads are only 1.3 times as fast as 8.

## The same rows

Here, 8 threads choose from only a few rows. The last column says how many attempts failed for each one that worked.

| Rows | SQLite | liteRust, one writer | liteRust, many writers | Conflicts for each commit |
|---|---|---|---|---|
| 1 | 805 (780 to 831) | 453 (437 to 460) | 627 (575 to 654) | 7.00 |
| 10 | 816 (678 to 832) | 449 (414 to 462) | 2238 (2170 to 2263) | 0.61 |
| 100 | 807 (153 to 857) | 449 (407 to 472) | 3169 (3144 to 3268) | 0.04 |
| 1000 | 813 (793 to 838) | 459 (444 to 483) | 3332 (3260 to 3401) | 0.01 |

**One row for everybody is the worst case.** All 8 threads begin, and one of them wins. The other seven get a conflict and start again. That is why the last column says 7. Two commits to the same row can never share a sync, because the second one must see the first one. So 8 threads are not faster than one, and SQLite wins.

**10 rows are already enough for a big difference.** And with 100 rows, only one of 20 transactions has to start again.

## What this means

| Your program | What fits |
|---|---|
| One thread writes, or changes are rare | One writer. It is simpler, and SQLite can read the file at any time |
| Many threads make small changes in different rows | Many writers |
| Everybody changes the same row, for example a counter | Many writers do not help. Collect the changes in the program, and write their sum |
| One thread has thousands of changes | One transaction for many of them |

## Did ordinary queries get slower?

Hardly. A cursor now has to look into two places, the B-tree and the version store. Without a store, one `if` skips this. To see what it costs, I put the code of steps 11 and 12 into one program. It runs each task with one version and then with the other one, 30 times. The table shows the median, with the middle half of the rounds in parentheses.

| Task with 50,000 rows | Step 11 | Step 12 | Step 12 / step 11 |
|---|---|---|---|
| Scan for one name | 30.3 ms (24.8 to 35.1) | 32.2 ms (25.3 to 36.6) | 1.02 (0.93 to 1.09) |
| Search one id in a transaction | 45.4 µs (41.2 to 48.5) | 44.2 µs (39.8 to 47.0) | 0.98 (0.87 to 1.10) |
| Read many rows through an index | 132 ms (112 to 171) | 158 ms (128 to 173) | 1.06 (0.99 to 1.18) |
| Sort by name | 93.5 ms (87.0 to 102) | 97.3 ms (90.9 to 104) | 1.01 (0.95 to 1.07) |
| Group by city | 14.9 ms (13.6 to 18.3) | 15.5 ms (13.6 to 16.9) | 1.02 (0.84 to 1.15) |
| Join by id | 369 ms (344 to 392) | 387 ms (369 to 405) | 1.04 (0.99 to 1.12) |
| `CREATE INDEX` | 75.2 ms (70.9 to 83.7) | 82.2 ms (75.4 to 86.6) | 1.05 (0.92 to 1.14) |
| Change all rows | 566 ms (538 to 596) | 571 ms (550 to 585) | 0.99 (0.92 to 1.11) |
| Insert 5,000 rows, one of them | 38.9 µs (35.2 to 41.3) | 39.9 µs (37.0 to 42.4) | 1.01 (0.91 to 1.16) |

The last column is the median of the 30 ratios, one for each pair of runs. They are between 0.98 and 1.06, and the middle half always includes 1.00. So if there is a difference, it is only a few percent.

## How far you can trust the numbers

- **The three ways are not equal in every point.** SQLite and liteRust with one writer work for many processes. The version store works only for the threads of one process.
- **The rounds are short.** In half a second, the row log does not reach the 1 MB after which its rows move into the B-trees. This work happens when the last connection closes, and the benchmark does not count it. So I also ran rounds of 6 seconds, which include it. With 16 threads, the version store made 5,277 commits per second, and SQLite made 765 (median of 3 rounds).
- **Another computer has another limit.** If a sync is slower, for example on a hard disk, sharing it helps even more. If the disk can answer at once, for example an SSD for servers with a battery, it helps less.

### The SSD needs breaks

In my first runs, all three ways sometimes fell from hundreds of commits per second to a few dozen, for many seconds. I thought that another program was using the disk. But it also happened when no other program did.

So I wrote a program that has no database at all. It only appends 40 bytes and syncs, for 50 seconds. For the first 30 seconds, the SSD made about 900 syncs per second. Then it made only about 70 per second for 12 seconds, and after that it was fast again. An SSD has work of its own to do, such as moving data to other places, and it seems to do this when we have given it enough syncs.

This changes no comparison, because every way needs the same disk. But whoever has bad luck gets a bad number. So now the benchmark waits while the disk is slow. A real program cannot do this. If it commits all the time, it gets these breaks too.

### My first version was unfair

In my first version of this benchmark, SQLite seemed to get three times slower with 16 threads. A round took only 400 ms, and it ended when each thread had finished its last commit. But for SQLite, this means that 15 sleeping threads wake up one after the other, and I counted all this waiting as work. I noticed it when a test with rounds of 6 seconds gave a completely different result.

Now a thread that still waits at the end of the round gives up, and only finished commits count. So if a result looks too good, change something that should not matter, such as the length of a round. If the result changes too, the benchmark measures something else than you think.
