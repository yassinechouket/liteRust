# Benchmark of step 11. Async I/O

[All benchmarks](README.md) | Before: [step 10, sort, group, and join](step-10-sort-group-join.md)

One thread can now run 16 scans at the same time. If the pages come from the SSD, this needs 0.23 s, and one scan after the other needs 1.18 s. If the pages are already in memory, waiting is not the problem, and one thread for each query is better.

## Run it

```console
cargo bench --bench async_io
```

The program is [benches/async_io.rs](../../benches/async_io.rs). It needs less than a minute.

## How it measures

There are 16 tables with 9,000 rows each. A table has about 1,000 pages, which are 4 MB. That is twice the size of the page cache of a connection. Each query is `SELECT max(note) FROM t1`, with another table for each query, so it has to read every page of its table.

The program runs 1, 2, 4, 8, and 16 of these queries in three ways:

| Way | Threads for queries | Who waits for the disk |
|---|---|---|
| One after the other | 1 | The query, as in the steps before |
| At the same time | 1 | Other threads. The queries take turns with `poll_next` |
| One thread for each | 1 to 16 | Each query, on its own thread, with its own connection |

liteRust has no asynchronous disk for real files. So the benchmark brings its own one for the second way. It gives each read to one of several helper threads, and as many reads can run at the same time as there are queries. The database does not notice this, because it only knows the traits `Disk` and `File`. A real program would use io_uring on Linux or IOCP on Windows, and would need no helper threads.

The pages come from two places:

- **From the SSD.** The files are opened so that the operating system does not keep copies of their pages (`FILE_FLAG_NO_BUFFERING` on Windows, `O_DIRECT` on Linux). So each read goes to the device.
- **From the memory of the operating system.** This is the normal case for a small database that was used before. A read is then only a copy.

The three ways take turns, and another one starts each round. A table shows the median of 7 rounds, with the fastest and the slowest round in parentheses. The program compares all answers with SQLite.

The numbers are from 2026-12-26: Windows 11, Intel Core i5-11400H with 6 cores, Rust 1.100.1. The computer was plugged in, and other programs used 24 to 45% of the processor. I ran the whole program three times. The tables show the first run, and the text only says what was true in all three.

## Pages from the SSD

| Pages from the SSD | One after the other | At the same time | One thread for each |
|---|---|---|---|
| 1 scan | 87.5 ms (86.2 to 95.9) | 105.3 ms (99.5 to 109.0) | 93.6 ms (86.8 to 100.6) |
| 2 scans | 199.1 ms (191.2 to 272.8) | 136.5 ms (133.0 to 143.4) | 111.4 ms (106.3 to 113.0) |
| 4 scans | 375.8 ms (365.0 to 443.6) | 141.1 ms (138.9 to 146.9) | 115.7 ms (113.2 to 120.9) |
| 8 scans | 677.5 ms (674.3 to 691.0) | 161.6 ms (155.9 to 166.0) | 143.2 ms (137.3 to 149.4) |
| 16 scans | 1180.0 ms (1084.9 to 1310.9) | 227.2 ms (223.2 to 236.0) | 232.4 ms (228.3 to 250.5) |

**16 scans at the same time are five times as fast as one after the other.** One scan spends about 90% of its time waiting: it needs 88 ms with the SSD, and 8 ms if the pages are in memory. The other scans use this time.

**With 16 scans, the SSD is the limit.** I measured it without a database. A small program with 16 threads that only read the same number of pages needs 219 to 230 ms. That is as long as the 16 queries. So the one database thread is fast enough to keep the SSD busy, and more threads for the queries would not help.

**The time does not stay the same from 2 to 16 scans, because an SSD is not 16 disks.** It works on several reads at the same time, but not on any number of them. In the [simulation](../lessons/11-async-io-and-simulation.md#algorithm-3-a-clock-that-is-only-a-number), the disk has no such limit, so 16 scans need almost the same time as one.

**The handover to the helper threads costs something.** A single scan has nothing else to do while it waits, but it still has to give each read to another thread and get it back. It needs 20 to 60% more time than with a blocking read. With 2 to 8 scans, one thread for each query is a little faster for the same reason, and "at the same time" needs 13 to 25% more.

## Pages from memory

| Pages from the memory of the operating system | One after the other | At the same time | One thread for each |
|---|---|---|---|
| 1 scan | 7.5 ms (5.7 to 8.6) | 33.2 ms (30.7 to 36.8) | 6.2 ms (5.8 to 9.0) |
| 2 scans | 15.5 ms (11.9 to 17.0) | 34.5 ms (34.1 to 37.7) | 10.8 ms (10.5 to 12.1) |
| 4 scans | 31.8 ms (23.6 to 36.1) | 32.4 ms (31.5 to 33.8) | 15.2 ms (13.7 to 17.1) |
| 8 scans | 65.2 ms (48.7 to 67.0) | 43.8 ms (41.9 to 48.5) | 21.7 ms (21.4 to 24.4) |
| 16 scans | 127.2 ms (95.8 to 132.4) | 83.2 ms (74.7 to 92.3) | 39.5 ms (38.7 to 42.3) |

**Now the handover costs more than the read.** A read is only a copy of 4 KB. For one scan, the way to another thread and back makes each page about 25 µs slower, and the scan needs four times as long.

**From 8 scans on, "at the same time" is faster than one after the other.** This is not because of async I/O. The helper threads copy the pages, so a part of the work happens on other cores.

**The work itself needs more cores.** With one thread for each query, 16 scans are three times as fast as one after the other. Here the processor is the limit, and one thread can only use one core.

## What this means

| The time goes into | What helps |
|---|---|
| Waiting for a disk or a network | Async I/O, or more threads |
| Work with the rows | More threads. Async I/O does not help |
| One single query | Neither. It needs read-ahead, see exercise 3 of [lesson 11](../lessons/11-async-io-and-simulation.md#exercises) |

If one thread for each query is as fast, why do databases use async I/O? The reasons are not in this table. Each of the 16 threads has its own connection here, and each connection has its own cache of 2 MB. The 16 scans on one thread share one. And a thread needs its own stack, and the operating system has to switch between all of them. With 16 queries, nobody notices this. With thousands of them, it matters. Turso also runs in the browser, where the main thread must not block at all.

## Did ordinary queries get slower?

No. For a file of the operating system, `start_read` reads at once, so a query never has to wait. But the scan now goes through a state machine and a `Poll` for each row. To see what this costs, I put the code of steps 10 and 11 into one program. It runs each task with one version and then with the other one, 40 times. The table shows the median, with the middle half of the rounds in parentheses.

| Task with 50,000 rows | Step 10 | Step 11 | Step 11 / step 10 |
|---|---|---|---|
| Scan for one name | 30.7 ms (28.7 to 34.6) | 30.0 ms (27.0 to 35.6) | 0.97 (0.90 to 1.05) |
| Search one id in a transaction | 24.2 µs (19.6 to 29.5) | 24.1 µs (20.0 to 28.6) | 1.05 (0.89 to 1.17) |
| Sort by name | 83.2 ms (72.8 to 91.7) | 80.1 ms (71.1 to 85.5) | 0.97 (0.89 to 1.05) |
| Group by city | 62.3 ms (58.8 to 69.3) | 62.1 ms (56.7 to 65.5) | 0.96 (0.82 to 1.03) |
| Join by id | 93.0 ms (73.3 to 108.2) | 94.5 ms (70.4 to 106.8) | 1.03 (0.92 to 1.15) |
| `CREATE INDEX` | 115.5 ms (98.7 to 152.0) | 114.4 ms (101.0 to 152.5) | 1.05 (0.86 to 1.16) |
| Change all rows | 815 ms (724 to 938) | 824 ms (734 to 1016) | 1.05 (0.91 to 1.17) |

The last column is the median of the 40 ratios, one for each pair of runs. All of them are close to 1, and some are above and some below. So there is no difference that I can measure. The computer was busier here than for the other tables, so do not compare these times with other pages.

## How far you can trust the numbers

- All reads go through the page order of one table after the other, which is the easiest case for an SSD. Searches in a mixed order can behave differently.
- The computer was not quiet, but the three runs agree. For 16 scans from the SSD, "at the same time" needed 226 to 228 ms in all of them.
- The helper threads are a replacement for a real asynchronous interface. With io_uring or IOCP, a single scan should lose less time. I have not measured that.
- SQLite is not in the tables. It reads with blocking calls, so it can only work like "one after the other" or "one thread for each".
