# Benchmarks

Each step that changes the speed has its own page. A page keeps the numbers of its step, so you can see what got better, and what did not.

| Page | What it measures | Main result |
|------|------------------|-------------|
| [Step 9. Indexes](step-09-indexes.md) | Searches and changes, with and without indexes | An index makes a search for one name 400 times faster |
| [Step 9b. Make it faster](step-09b-performance.md) | The same tasks, before and after three changes | Scans need 40 to 60% less time |
| [Step 10. Sort, group, and join](step-10-sort-group-join.md) | Sorts, groups, joins, and the new `CREATE INDEX` | `CREATE INDEX` is 6 times faster, and a sort takes up to twice as long as in SQLite |
| [Step 11. Async I/O](step-11-async-io.md) | Up to 16 scans at the same time, with pages from the SSD and from memory | 16 scans on one thread are five times as fast as one after the other, if they wait for the SSD |
| [Step 12. Concurrent writers](step-12-concurrent-writers.md) | Up to 16 threads that change rows at the same time | 16 threads make 6,400 safe commits per second. SQLite makes 820 |

## Progress

Do not compare a number of one page with a number of another page. The computer was busy in a different way each time. For this table, all versions ran on the same day, in turns:

| Task | Step 7 | Step 8 | Step 9 | Step 9b | Step 10 | Step 11 | Step 12 | SQLite |
|---|---|---|---|---|---|---|---|---|
| Scan 50,000 rows for one name | 51.9 ms (40.8 to 56.0) | 36.1 ms (34.7 to 40.5) | 36.2 ms (34.3 to 68.9) | 18.0 ms (17.7 to 21.6) | 18.7 ms (18.4 to 21.6) | 17.2 ms (16.8 to 24.6) | 16.7 ms (16.4 to 18.6) | 5.7 ms (5.3 to 7.3) |
| Search one id | 6.8 ms (6.4 to 8.7) | 7.1 ms (6.8 to 8.1) | 107 µs (104 to 254) | 111 µs (94 to 136) | 116 µs (104 to 142) | 124 µs (113 to 155) | 118 µs (102 to 140) | 48.3 µs (41.5 to 62.1) |
| Search one id in a transaction | - | 7.7 ms (6.6 to 10.1) | 20.7 µs (17.6 to 32.7) | 19.7 µs (17.9 to 28.4) | 24.6 µs (21.1 to 40.1) | 23.4 µs (21.4 to 35.8) | 23.7 µs (22.7 to 30.4) | 8.8 µs (7.4 to 12.1) |
| Search one name with an index | - | - | 127 µs (113 to 241) | 129 µs (121 to 139) | 135 µs (123 to 141) | 135 µs (119 to 152) | 143 µs (123 to 172) | 56.2 µs (49.0 to 81.8) |
| Read 40,000 rows through an index | - | - | 235 ms (207 to 307) | 185 ms (177 to 212) | 192 ms (176 to 228) | 188 ms (172 to 235) | 195 ms (176 to 212) | 98.3 ms (94.9 to 124.6) |
| Sort 50,000 rows | - | - | - | - | 54.2 ms (47.2 to 66.6) | 54.6 ms (48.1 to 79.3) | 51.2 ms (49.5 to 59.3) | 37.9 ms (37.3 to 59.9) |
| Group 50,000 rows by city | - | - | - | - | 35.4 ms (32.3 to 67.5) | 35.7 ms (31.8 to 58.9) | 34.2 ms (30.0 to 53.7) | 21.0 ms (19.8 to 32.4) |
| Join 50,000 rows by id | - | - | - | - | 47.2 ms (40.2 to 55.6) | 42.8 ms (38.7 to 73.6) | 42.7 ms (37.7 to 45.7) | 10.3 ms (9.8 to 16.4) |
| Insert one of 50,000 rows | 8.2 µs (7.8 to 12.7) | 13.1 µs (11.5 to 15.3) | 9.2 µs (8.8 to 16.0) | 7.4 µs (7.1 to 13.4) | 11.0 µs (7.4 to 13.9) | 8.2 µs (7.0 to 11.5) | 8.2 µs (7.1 to 27.9) | 0.9 µs (0.8 to 4.5) |
| Insert one of 50,000 rows, 2 indexes | - | - | 42.4 µs (29.0 to 45.4) | 21.8 µs (19.0 to 28.7) | 29.0 µs (19.0 to 32.7) | 21.3 µs (18.5 to 44.0) | 22.5 µs (19.1 to 35.2) | 4.6 µs (4.3 to 9.2) |
| `CREATE INDEX` for 50,000 rows | - | - | 854 ms (580 to 923) | 400 ms (303 to 540) | 109 ms (48 to 130) | 58.6 ms (47.7 to 611.8) | 61.7 ms (45.1 to 390.4) | 36.4 ms (34.4 to 102.6) |

A dash means that this step cannot do the task yet. Each number is the median of 7 rounds on 2026-12-28: Windows 11, Intel Core i5-11400H with 6 cores, Rust 1.100.1, SQLite from `rusqlite` 0.44. The computer was plugged in. Other programs used 30% of the processor before the measurement, and 31% after it.

What the steps have changed:

- **Step 8, the log.** An `INSERT` of many rows got slower. Before, the new pages went directly into the database file. Now they go into the log first, with a checksum for each page.
- **Step 9, indexes.** A search for one id fell from 7.1 ms to 0.11 ms. The planner now sees that `id` is the key of the table, and goes directly to the row. Before, every search was a scan.
- **Step 9b, performance.** Scans, inserts with indexes, and `CREATE INDEX` got faster. The [page of step 9b](step-09b-performance.md) explains the three changes.
- **Step 10, sort, group, and join.** Three new kinds of queries, and `CREATE INDEX` is 4 to 7 times faster than in step 9b. Short searches in a transaction got a little slower, and the [page of step 10](step-10-sort-group-join.md#what-got-slower) explains why.
- **Step 11, async I/O.** Nothing changes in this table, because each task here is one query, and the files are already in memory. The small differences to step 10 are chance: a [direct comparison](step-11-async-io.md#did-ordinary-queries-get-slower) shows none. The new step helps when many scans wait for the disk at the same time.
- **Step 12, concurrent writers.** Nothing changes in this table either, because each task here has only one connection and no version store. A [direct comparison](step-12-concurrent-writers.md#did-ordinary-queries-get-slower) shows a few percent at most. With many threads that write, the difference is large.

SQLite is still faster in every row. The gap is smallest for a sort (1.4 times) and largest for inserts without an index (9 times).

One of the gaps shows a nice trick. The join asks for `b.id = a.id + 1`, so each search wants the row after the last one. SQLite notices this and only moves its cursor to the next row. liteRust starts again at the root for each row, and needs about 4 times as long.

### One number is misleading

The table says that the scan got faster from step 7 to step 8, from 52 to 36 ms. But step 8 did not change the scan. So where does the difference come from?

When I saw this for the first time, I measured the two steps again. Then step 8 was the slow one, with 63 ms against 42 ms. A new build changed nothing, and neither did another order. But I had started the first measurement in PowerShell and the second one in Git Bash, and a program gets different environment variables from them. So I started the program of step 8 with other variables, and changed nothing else. Its best round fell from 59 ms to between 37 and 40 ms. The high number of step 7 in the table probably has the same reason.

A scan does not read these variables. But the operating system puts them into the memory of the process, and their size can move other data to other addresses. Then the same instructions can hit or miss the cache of the processor. This is a known trap, and [this article](https://www.cs.cornell.edu/courses/cs6120/2019fa/blog/measurement/) tells the story of the paper that made it famous.

So do not trust a difference below 1.5 times between two columns if you do not know a reason for it, even if the ranges do not overlap. To find a small difference, put both versions into one program and let them take turns. The pages of steps 10, 11, and 12 do this.

## Run it

```console
cargo bench --bench indexes
cargo bench --bench queries
cargo bench --bench async_io
cargo bench --bench writers
python benches/progress.py origin/step-07-writes origin/step-08-wal origin/step-09-indexes origin/step-09b-performance origin/step-10-sort-group-join origin/step-11-async-io .
```

- The first two programs compare the newest code with SQLite, and print the tables of steps 9 and 10. Each needs one to three minutes.
- `async_io` compares three ways to run many scans, and prints the tables of step 11. It needs less than a minute.
- `writers` compares SQLite with liteRust, with and without a version store, and prints the tables of step 12. It needs about three minutes.
- `progress.py` builds the code of several steps and prints the table above. A dot means the files as they are now. It needs several minutes, because it builds each step.

## Rules for every number

- Both engines are optimized builds, and work on copies of the same file. SQLite has its default settings, except where a page says something else.
- The engines run in turns, at least 7 rounds. A table shows the median, with the fastest and the slowest round in parentheses.
- The program compares the results of both engines. It stops if they are different, so nobody wins with a wrong answer.
- Look at the ranges. If the ranges of two numbers overlap, the difference can be chance. And two programs can differ for a reason that has nothing to do with the code, see [above](#one-number-is-misleading).
- These numbers show how the parts of a database behave. They do not make liteRust a competitor of SQLite.
