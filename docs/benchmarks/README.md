# Benchmarks

Each step that changes the speed has its own page. A page keeps the numbers of its step, so you can see what got better, and what did not.

| Page | What it measures | Main result |
|------|------------------|-------------|
| [Step 9. Indexes](step-09-indexes.md) | Searches and changes, with and without indexes | An index makes a search for one name 400 times faster |
| [Step 9b. Make it faster](step-09b-performance.md) | The same tasks, before and after three changes | Scans need 40 to 60% less time |
| [Step 10. Sort, group, and join](step-10-sort-group-join.md) | Sorts, groups, joins, and the new `CREATE INDEX` | `CREATE INDEX` is 6 times faster, and a sort takes up to twice as long as in SQLite |
| [Step 11. Async I/O](step-11-async-io.md) | Up to 16 scans at the same time, with pages from the SSD and from memory | 16 scans on one thread are five times as fast as one after the other, if they wait for the SSD |
| [Step 12. Concurrent writers](step-12-concurrent-writers.md) | Up to 16 threads that change rows at the same time | 16 threads make 6,400 safe commits per second. SQLite makes 820 |
| [Step 12b. Faster commits](step-12b-faster-commits.md) | One writer, before and after | 1.6 times as many commits per second, and short queries in half of the time |
| [The check in the log](step-08-log-check.md) | Reads from the log, before and after a bug fix of step 8 | The fix costs 5 µs for a page from the log, and nothing for a page in the cache |

## Progress

Do not compare a number of one page with a number of another page. The computer was busy in a different way each time. For this table, all versions ran on the same day, in turns:

| Task | Step 7 | Step 8 | Step 9 | Step 9b | Step 10 | Step 11 | Step 12 | Step 12b | SQLite |
|---|---|---|---|---|---|---|---|---|---|
| Scan 50,000 rows for one name | 49.0 ms (38.6 to 71.9) | 43.7 ms (39.8 to 88.1) | 43.0 ms (41.0 to 55.9) | 38.6 ms (21.5 to 49.8) | 24.3 ms (21.3 to 38.3) | 20.5 ms (19.7 to 28.8) | 21.4 ms (19.2 to 26.9) | 23.3 ms (20.1 to 54.9) | 7.4 ms (6.7 to 19.8) |
| Search one id | 10.4 ms (9.0 to 11.8) | 10.1 ms (8.8 to 11.3) | 129 µs (117 to 163) | 138 µs (125 to 299) | 140 µs (121 to 196) | 144 µs (127 to 276) | 144 µs (125 to 467) | 89.2 µs (72.3 to 109.4) | 62.4 µs (53.0 to 65.8) |
| Search one id in a transaction | - | 11.3 ms (10.5 to 13.1) | 21.8 µs (20.7 to 25.5) | 27.0 µs (22.1 to 36.5) | 27.3 µs (24.4 to 40.9) | 29.6 µs (24.6 to 44.7) | 28.4 µs (24.4 to 90.9) | 33.4 µs (26.0 to 62.7) | 10.0 µs (9.6 to 11.8) |
| Search one name with an index | - | - | 157 µs (139 to 302) | 186 µs (140 to 384) | 176 µs (140 to 197) | 180 µs (138 to 431) | 179 µs (150 to 217) | 92.7 µs (86.5 to 139.8) | 65.1 µs (54.3 to 289.6) |
| Read 40,000 rows through an index | - | - | 287 ms (249 to 412) | 248 ms (213 to 279) | 282 ms (217 to 541) | 250 ms (213 to 403) | 249 ms (209 to 309) | 260 ms (208 to 448) | 125 ms (113 to 163) |
| Sort 50,000 rows | - | - | - | - | 90.2 ms (64.9 to 192.1) | 79.4 ms (64.5 to 190.5) | 88.7 ms (62.3 to 214.4) | 71.3 ms (58.2 to 92.3) | 51.8 ms (40.2 to 65.0) |
| Group 50,000 rows by city | - | - | - | - | 56.4 ms (39.8 to 76.9) | 53.3 ms (34.9 to 76.9) | 65.3 ms (35.6 to 144.3) | 48.5 ms (37.0 to 61.9) | 25.5 ms (24.5 to 37.5) |
| Join 50,000 rows by id | - | - | - | - | 53.2 ms (43.8 to 68.7) | 58.0 ms (44.5 to 82.1) | 72.5 ms (50.0 to 110.6) | 53.8 ms (42.5 to 85.2) | 12.4 ms (11.5 to 26.2) |
| Insert one of 50,000 rows | 12.5 µs (9.6 to 17.4) | 15.6 µs (13.0 to 88.7) | 11.0 µs (10.3 to 12.8) | 9.0 µs (7.6 to 17.1) | 10.4 µs (7.8 to 15.9) | 9.0 µs (8.6 to 13.6) | 11.0 µs (8.3 to 18.1) | 8.8 µs (8.2 to 10.5) | 1.0 µs (0.9 to 6.0) |
| Insert one of 50,000 rows, 2 indexes | - | - | 48.7 µs (40.0 to 54.8) | 31.7 µs (24.4 to 34.1) | 30.7 µs (29.0 to 39.5) | 30.2 µs (27.9 to 73.3) | 31.1 µs (27.2 to 38.4) | 25.9 µs (22.1 to 36.3) | 6.0 µs (5.1 to 12.9) |
| `CREATE INDEX` for 50,000 rows | - | - | 898 ms (774 to 1009) | 595 ms (475 to 736) | 82.3 ms (62.5 to 128.8) | 79.6 ms (59.1 to 376.3) | 83.0 ms (76.7 to 98.2) | 83.8 ms (68.1 to 142.8) | 48.7 ms (40.1 to 432.5) |

A dash means that this step cannot do the task yet. Each number is the median of 7 rounds on 2026-12-28: Windows 11, Intel Core i5-11400H with 6 cores, Rust 1.100.1, SQLite from `rusqlite` 0.44. The computer was plugged in. Other programs used 44% of the processor before the measurement, and 48% after it. This is more than in earlier versions of this table, so most numbers are higher here, also those of SQLite.

What the steps have changed:

- **Step 8, the log.** An `INSERT` of many rows got slower. Before, the new pages went directly into the database file. Now they go into the log first, with a checksum for each page.
- **Step 9, indexes.** A search for one id fell from 10.1 ms to 0.13 ms. The planner now sees that `id` is the key of the table, and goes directly to the row. Before, every search was a scan.
- **Step 9b, performance.** Scans, inserts with indexes, and `CREATE INDEX` got faster. The [page of step 9b](step-09b-performance.md) explains the three changes. In this table, the scan of step 9b looks almost as slow as before, but [this is misleading](#one-number-is-misleading).
- **Step 10, sort, group, and join.** Three new kinds of queries, and `CREATE INDEX` is 4 to 7 times faster than in step 9b. Short searches in a transaction got a few microseconds slower. The table hides this, but the [page of step 10](step-10-sort-group-join.md#what-got-slower) shows and explains it.
- **Step 11, async I/O.** Nothing changes in this table, because each task here is one query, and the files are already in memory. The differences to step 10 are chance: a [direct comparison](step-11-async-io.md#did-ordinary-queries-get-slower) shows none. The new step helps when many scans wait for the disk at the same time.
- **Step 12, concurrent writers.** Nothing changes in this table either, because each task here has only one connection and no version store. A [direct comparison](step-12-concurrent-writers.md#did-ordinary-queries-get-slower) shows a few percent at most. With many threads that write, the difference is large.
- **Step 12b, faster commits.** The two short searches outside of a transaction need 38% and 48% less time, because they opened the log each time. No other task here commits often enough to show a change. The search in a transaction looks slower, but a [direct comparison](step-12b-faster-commits.md#did-other-queries-get-slower) shows no difference. The [next table](#commits-with-one-writer) shows the commits.

SQLite is still faster in every row. The gap is smallest for a sort and for the two short searches outside of a transaction (1.4 times). It is largest for inserts without an index (9 times).

One of the gaps shows a nice trick. The join asks for `b.id = a.id + 1`, so each search wants the row after the last one. SQLite notices this and only moves its cursor to the next row. liteRust starts again at the root for each row, and needs about 4 times as long.

### Commits with one writer

Here, one thread changes one row in each transaction, and waits for the disk each time. All versions ran in one program, in turns:

| Commits per second | Step 12 | Step 12b | SQLite | Only the disk |
|---|---|---|---|---|
| One writer | 369 (151 to 418) | 574 (500 to 710) | 720 (487 to 803) | 810 (583 to 884) |

A higher number is better. The [page of step 12b](step-12b-faster-commits.md) explains how a small question saves one millisecond for each commit.

### One number is misleading

The table says that the scan got faster from step 9b to step 10, from 39 to 24 ms. But step 10 did not change the scan. When I made this table for step 12, both needed about 18 ms. And here too, their fastest rounds are almost equal, with 21.5 and 21.3 ms. So where does the difference come from?

One reason is that other programs were busy. But there is a second one, which is harder to see. In an earlier table, the scan of step 7 needed 52 ms, and the scan of step 8 only 36 ms, although step 8 did not change it either. I measured the two steps again. Then step 8 was the slow one, with 63 ms against 42 ms. A new build changed nothing, and neither did another order. But I had started the first measurement in PowerShell and the second one in Git Bash, and a program gets different environment variables from them. So I started the program of step 8 with other variables, and changed nothing else. Its best round fell from 59 ms to between 37 and 40 ms.

A scan does not read these variables. But the operating system puts them into the memory of the process, and their size can move other data to other addresses. Then the same instructions can hit or miss the cache of the processor. This is a known trap, and [this article](https://www.cs.cornell.edu/courses/cs6120/2019fa/blog/measurement/) tells the story of the paper that made it famous.

So do not trust a difference below 1.5 times between two columns if you do not know a reason for it, even if the ranges do not overlap. To find a small difference, put both versions into one program and let them take turns. The pages of steps 10, 11, 12, and 12b do this.

## Run it

```console
cargo bench --bench indexes
cargo bench --bench queries
cargo bench --bench async_io
cargo bench --bench writers
python benches/progress.py origin/step-07-writes origin/step-08-wal origin/step-09-indexes origin/step-09b-performance origin/step-10-sort-group-join origin/step-11-async-io origin/step-12-concurrent-writers .
```

- The first two programs compare the newest code with SQLite, and print the tables of steps 9 and 10. Each needs one to three minutes.
- `async_io` compares three ways to run many scans, and prints the tables of step 11. It needs less than a minute.
- `writers` compares SQLite with liteRust, with and without a version store, and prints the tables of step 12. Its column "one writer" shows the change of step 12b. It needs about three minutes.
- `progress.py` builds the code of several steps and prints the table above. A dot means the files as they are now. It needs several minutes, because it builds each step.

## Rules for every number

- Both engines are optimized builds, and work on copies of the same file. SQLite has its default settings, except where a page says something else.
- The engines run in turns, at least 7 rounds. A table shows the median, with the fastest and the slowest round in parentheses.
- The program compares the results of both engines. It stops if they are different, so nobody wins with a wrong answer.
- Look at the ranges. If the ranges of two numbers overlap, the difference can be chance. And two programs can differ for a reason that has nothing to do with the code, see [above](#one-number-is-misleading).
- These numbers show how the parts of a database behave. They do not make liteRust a competitor of SQLite.
