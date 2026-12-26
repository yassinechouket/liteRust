# Benchmarks

Each step that changes the speed has its own page. A page keeps the numbers of its step, so you can see what got better, and what did not.

| Page | What it measures | Main result |
|------|------------------|-------------|
| [Step 9. Indexes](step-09-indexes.md) | Searches and changes, with and without indexes | An index makes a search for one name 400 times faster |
| [Step 9b. Make it faster](step-09b-performance.md) | The same tasks, before and after three changes | Scans need 40 to 60% less time |
| [Step 10. Sort, group, and join](step-10-sort-group-join.md) | Sorts, groups, joins, and the new `CREATE INDEX` | `CREATE INDEX` is 6 times faster, and a sort takes up to twice as long as in SQLite |
| [Step 11. Async I/O](step-11-async-io.md) | Up to 16 scans at the same time, with pages from the SSD and from memory | 16 scans on one thread are five times as fast as one after the other, if they wait for the SSD |

## Progress

Do not compare a number of one page with a number of another page. The computer was busy in a different way each time. For this table, all versions ran on the same day, in turns:

| Task | Step 7 | Step 8 | Step 9 | Step 9b | Step 10 | Step 11 | SQLite |
|---|---|---|---|---|---|---|---|
| Scan 50,000 rows for one name | 62.1 ms (59.0 to 98.2) | 40.1 ms (36.0 to 94.6) | 42.5 ms (39.3 to 92.2) | 20.7 ms (19.1 to 22.9) | 20.9 ms (19.4 to 23.5) | 20.3 ms (19.2 to 28.8) | 6.4 ms (5.7 to 7.2) |
| Search one id | 7.8 ms (7.3 to 16.5) | 9.1 ms (7.6 to 17.4) | 132 µs (112 to 172) | 127 µs (109 to 133) | 131 µs (124 to 140) | 148 µs (126 to 175) | 54.2 µs (48.0 to 63.0) |
| Search one id in a transaction | - | 10.0 ms (8.5 to 18.1) | 20.8 µs (19.0 to 22.9) | 22.0 µs (19.2 to 24.3) | 27.8 µs (23.3 to 43.0) | 27.5 µs (25.0 to 40.2) | 9.2 µs (8.1 to 12.8) |
| Search one name with an index | - | - | 135 µs (128 to 159) | 137 µs (131 to 151) | 150 µs (136 to 195) | 153 µs (138 to 186) | 70.6 µs (55.0 to 91.0) |
| Read 40,000 rows through an index | - | - | 256 ms (224 to 282) | 212 ms (194 to 243) | 223 ms (195 to 271) | 233 ms (206 to 243) | 123 ms (114 to 166) |
| Sort 50,000 rows | - | - | - | - | 63.4 ms (60.5 to 83.9) | 59.9 ms (56.1 to 83.4) | 47.9 ms (41.9 to 72.2) |
| Group 50,000 rows by city | - | - | - | - | 38.0 ms (36.3 to 41.0) | 38.4 ms (33.4 to 47.5) | 24.4 ms (22.5 to 35.9) |
| Join 50,000 rows by id | - | - | - | - | 47.7 ms (44.7 to 51.4) | 54.1 ms (41.5 to 71.9) | 12.0 ms (11.5 to 21.0) |
| Insert one of 50,000 rows | 11.1 µs (8.5 to 19.4) | 15.9 µs (13.2 to 23.5) | 11.2 µs (9.5 to 19.3) | 8.1 µs (7.3 to 11.7) | 8.0 µs (7.3 to 8.9) | 8.0 µs (7.6 to 9.9) | 1.3 µs (0.9 to 4.8) |
| Insert one of 50,000 rows, 2 indexes | - | - | 47.2 µs (32.5 to 61.4) | 23.7 µs (21.4 to 33.9) | 25.8 µs (20.0 to 30.3) | 26.7 µs (21.2 to 31.1) | 6.0 µs (5.1 to 10.9) |
| `CREATE INDEX` for 50,000 rows | - | - | 847 ms (700 to 945) | 539 ms (328 to 555) | 72.8 ms (60.8 to 380.7) | 77.1 ms (70.9 to 84.9) | 38.0 ms (33.9 to 180.5) |

A dash means that this step cannot do the task yet. Each number is the median of 7 rounds on 2026-12-26: Windows 11, Intel Core i5-11400H with 6 cores, Rust 1.100.1, SQLite from `rusqlite` 0.44. The computer was plugged in. Other programs used 26% of the processor before the measurement, and 52% after it.

What the steps have changed:

- **Step 8, the log.** An `INSERT` of many rows got slower. Before, the new pages went directly into the database file. Now they go into the log first, with a checksum for each page.
- **Step 9, indexes.** A search for one id fell from 9.1 ms to 0.13 ms. The planner now sees that `id` is the key of the table, and goes directly to the row. Before, every search was a scan.
- **Step 9b, performance.** Scans, inserts with indexes, and `CREATE INDEX` got faster. The [page of step 9b](step-09b-performance.md) explains the three changes.
- **Step 10, sort, group, and join.** Three new kinds of queries, and `CREATE INDEX` is 5 to 7 times faster than in step 9b. Short searches in a transaction got a little slower, and the [page of step 10](step-10-sort-group-join.md#what-got-slower) explains why.
- **Step 11, async I/O.** Nothing changes in this table, because each task here is one query, and the files are already in memory. The small differences to step 10 are chance: a [direct comparison](step-11-async-io.md#did-ordinary-queries-get-slower) shows none. The new step helps when many scans wait for the disk at the same time.

SQLite is still faster in every row. The gap is smallest for a sort (1.3 times) and largest for inserts without an index (6 times).

One of the gaps shows a nice trick. The join asks for `b.id = a.id + 1`, so each search wants the row after the last one. SQLite notices this and only moves its cursor to the next row. liteRust starts again at the root for each row, and needs 4.5 times as long.

### One number is misleading

The table says that the scan got faster from step 7 to step 8, from 62 to 40 ms. But step 8 did not change the scan. So where does the difference come from?

I measured the two steps again, and now step 8 was the slow one, with 63 ms against 42 ms. A new build changed nothing, and neither did another order. But I had started the first measurement in PowerShell and the second one in Git Bash, and a program gets different environment variables from them. So I started the program of step 8 with other variables, and changed nothing else. Its best round fell from 59 ms to between 37 and 40 ms. The high number of step 7 in the table probably has the same reason.

A scan does not read these variables. But the operating system puts them into the memory of the process, and their size can move other data to other addresses. Then the same instructions can hit or miss the cache of the processor. This is a known trap, and [this article](https://www.cs.cornell.edu/courses/cs6120/2019fa/blog/measurement/) tells the story of the paper that made it famous.

So do not trust a difference below 1.5 times between two columns if you do not know a reason for it, even if the ranges do not overlap. To find a small difference, put both versions into one program and let them take turns. The pages of steps 10 and 11 do this.

## Run it

```console
cargo bench --bench indexes
cargo bench --bench queries
cargo bench --bench async_io
python benches/progress.py origin/step-07-writes origin/step-08-wal origin/step-09-indexes origin/step-09b-performance origin/step-10-sort-group-join .
```

- The first two programs compare the newest code with SQLite, and print the tables of steps 9 and 10. Each needs one to three minutes.
- `async_io` compares three ways to run many scans, and prints the tables of step 11. It needs less than a minute.
- `progress.py` builds the code of several steps and prints the table above. A dot means the files as they are now. It needs several minutes, because it builds each step.

## Rules for every number

- Both engines are optimized builds, and work on copies of the same file. SQLite has its default settings, except where a page says something else.
- The engines run in turns, at least 7 rounds. A table shows the median, with the fastest and the slowest round in parentheses.
- The program compares the results of both engines. It stops if they are different, so nobody wins with a wrong answer.
- Look at the ranges. If the ranges of two numbers overlap, the difference can be chance. And two programs can differ for a reason that has nothing to do with the code, see [above](#one-number-is-misleading).
- These numbers show how the parts of a database behave. They do not make liteRust a competitor of SQLite.
