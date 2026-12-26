# Benchmarks

Each step that changes the speed has its own page. A page keeps the numbers of its step, so you can see what got better, and what did not.

| Page | What it measures | Main result |
|------|------------------|-------------|
| [Step 9. Indexes](step-09-indexes.md) | Searches and changes, with and without indexes | An index makes a search for one name 400 times faster |
| [Step 9b. Make it faster](step-09b-performance.md) | The same tasks, before and after three changes | Scans need 40 to 60% less time |
| [Step 10. Sort, group, and join](step-10-sort-group-join.md) | Sorts, groups, joins, and the new `CREATE INDEX` | `CREATE INDEX` is 6 times faster, and a sort takes up to twice as long as in SQLite |

## Progress

Do not compare a number of one page with a number of another page. The computer was busy in a different way each time. For this table, all versions ran on the same day, in turns:

| Task | Step 7 | Step 8 | Step 9 | Step 9b | Step 10 | SQLite |
|---|---|---|---|---|---|---|
| Scan 50,000 rows for one name | 40.1 ms (37.6 to 51.4) | 42.5 ms (38.0 to 46.0) | 41.9 ms (38.0 to 49.1) | 33.6 ms (22.8 to 41.5) | 23.0 ms (21.1 to 30.3) | 7.2 ms (6.0 to 9.6) |
| Search one id | 8.2 ms (7.1 to 9.2) | 8.4 ms (7.4 to 9.1) | 126 µs (115 to 161) | 127 µs (113 to 138) | 144 µs (127 to 157) | 55.4 µs (47.2 to 68.4) |
| Search one id in a transaction | - | 9.0 ms (8.1 to 9.5) | 22.3 µs (20.6 to 31.6) | 21.4 µs (19.0 to 31.0) | 29.1 µs (24.7 to 38.8) | 9.4 µs (8.7 to 14.6) |
| Search one name with an index | - | - | 144 µs (131 to 177) | 139 µs (131 to 162) | 171 µs (139 to 190) | 59.5 µs (56.5 to 69.4) |
| Read 40,000 rows through an index | - | - | 292 ms (240 to 386) | 226 ms (201 to 286) | 220 ms (197 to 282) | 120 ms (102 to 155) |
| Sort 50,000 rows | - | - | - | - | 60.9 ms (54.3 to 133.9) | 48.1 ms (39.8 to 65.1) |
| Group 50,000 rows by city | - | - | - | - | 42.5 ms (35.4 to 66.5) | 25.4 ms (22.8 to 26.6) |
| Join 50,000 rows by id | - | - | - | - | 53.4 ms (46.0 to 74.4) | 11.8 ms (11.3 to 16.5) |
| Insert one of 50,000 rows | 9.3 µs (8.4 to 11.3) | 13.9 µs (12.5 to 19.4) | 12.2 µs (9.4 to 18.8) | 10.5 µs (7.7 to 28.5) | 8.3 µs (7.2 to 14.7) | 1.0 µs (1.0 to 1.4) |
| Insert one of 50,000 rows, 2 indexes | - | - | 44.9 µs (34.0 to 74.1) | 28.1 µs (21.2 to 60.2) | 24.7 µs (22.0 to 31.6) | 5.8 µs (5.1 to 6.3) |
| `CREATE INDEX` for 50,000 rows | - | - | 834 ms (753 to 940) | 494 ms (373 to 1088) | 78.9 ms (59.4 to 129.4) | 39.2 ms (36.8 to 45.0) |

A dash means that this step cannot do the task yet. Each number is the median of 7 rounds on 2026-12-26: Windows 11, Intel Core i5-11400H with 6 cores, Rust 1.100.1, SQLite from `rusqlite` 0.44. The computer was plugged in, and other programs used 30 to 40% of the processor.

What the steps have changed:

- **Step 8, the log.** An `INSERT` of many rows got slower. Before, the new pages went directly into the database file. Now they go into the log first, with a checksum for each page.
- **Step 9, indexes.** A search for one id fell from 8.4 ms to 0.13 ms. The planner now sees that `id` is the key of the table, and goes directly to the row. Before, every search was a scan.
- **Step 9b, performance.** Scans, inserts with indexes, and `CREATE INDEX` got faster. The number for the scan has a wide range here. The [page of step 9b](step-09b-performance.md) measured 22 ms, about the same as step 10.
- **Step 10, sort, group, and join.** Three new kinds of queries, and `CREATE INDEX` is about 6 times faster than in step 9b. Short searches in a transaction got a little slower, and the [page of step 10](step-10-sort-group-join.md#what-got-slower) explains why.

SQLite is still faster in every row. The gap is smallest for a sort with a long note (1.3 times) and largest for inserts without an index (8 times).

One of the gaps shows a nice trick. The join asks for `b.id = a.id + 1`, so each search wants the row after the last one. SQLite notices this and only moves its cursor to the next row. liteRust starts again at the root for each row, and needs 4.5 times as long.

## Run it

```console
cargo bench --bench indexes
cargo bench --bench queries
python benches/progress.py origin/step-07-writes origin/step-08-wal origin/step-09-indexes origin/step-09b-performance .
```

- The first two programs compare the newest code with SQLite, and print the tables of steps 9 and 10. Each needs one to three minutes.
- `progress.py` builds the code of several steps and prints the table above. A dot means the files as they are now. It needs several minutes, because it builds each step.

## Rules for every number

- Both engines are optimized builds, and work on copies of the same file. SQLite has its default settings, except where a page says something else.
- The engines run in turns, at least 7 rounds. A table shows the median, with the fastest and the slowest round in parentheses.
- The program compares the results of both engines. It stops if they are different, so nobody wins with a wrong answer.
- Look at the ranges. If the ranges of two numbers overlap, the difference can be chance.
- These numbers show how the parts of a database behave. They do not make liteRust a competitor of SQLite.
