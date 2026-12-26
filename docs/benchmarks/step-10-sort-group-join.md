# Benchmark of step 10. Sort, group, and join

[All benchmarks](README.md) | Before: [step 9b, make it faster](step-09b-performance.md) | Next: [step 11, async I/O](step-11-async-io.md)

liteRust can now sort, group, and join. A sort by name takes about twice as long as in SQLite, and a big join takes about 10% longer. `CREATE INDEX` is now about 6 times faster than before, because it sorts first. A short search inside of a transaction needs 5 to 8 µs more than before, because the planner has more to think about.

## Run it

```console
cargo bench --bench queries
```

The program is [benches/queries.rs](../../benches/queries.rs). It needs about a minute, and it prints the tables for sorts, groups, and joins. The numbers for `CREATE INDEX` come from [benches/progress.py](../../benches/progress.py), see the [overview](README.md#run-it).

## How it measures

- `people` has 50,000 rows, each with a name, one of 33 cities, and a note of 68 characters. `visits` has 100,000 rows, two for each person, in a mixed order.
- Both engines get the same file and the same SQL, and they take turns. The program reads all rows of each result and compares them after each round.
- A table shows the median of 7 rounds, with the fastest and the slowest round in parentheses.
- Indexes and `ANALYZE` come from SQLite before the measurement, so both engines have the same ones.

The numbers are from 2026-12-26: Windows 11, Intel Core i5-11400H with 6 cores, Rust 1.100.1, SQLite from `rusqlite` 0.44. The computer ran on battery, and other programs used about 40% of the processor.

I ran the whole program five times. The tables show the run in which the other programs used the least of the processor. The text only says what was true in all five runs.

## Sorts

| Sort 50,000 rows | liteRust | SQLite |
|---|---|---|
| Read them without a sort | 28.5 ms (20.6 to 45.7) | 10.9 ms (8.2 to 16.4) |
| By number | 30.8 ms (27.5 to 63.3) | 18.7 ms (15.1 to 23.2) |
| By name | 58.9 ms (48.4 to 71.4) | 32.7 ms (27.4 to 44.1) |
| By name, with a note of 68 characters, 7 MB | 95.0 ms (81.9 to 146.7) | 72.8 ms (56.7 to 133.8) |
| By city and name, `NOCASE` | 73.0 ms (59.5 to 81.8) | 83.2 ms (65.6 to 96.7) |
| By name, only the first 10 | 28.4 ms (27.5 to 32.0) | 12.1 ms (10.5 to 13.3) |
| By name, with an index | 27.5 ms (25.1 to 32.9) | 10.7 ms (9.4 to 11.6) |
| By name, only the first 10, with an index | 248.5 µs (168.2 to 260.7) | 85.4 µs (67.6 to 120.2) |

**A sort by name takes about twice as long as in SQLite.** The first row reads the same rows without a sort. If you subtract it, the sort itself costs 30 ms in liteRust and 22 ms in SQLite. In the other runs, it was up to 51 ms and 29 ms. The rest of the gap is the scan, which was already slower before this step.

**Encoded keys help most when a comparison is hard.** "By city and name, `NOCASE`" compares two texts, and one of them without looking at the case. SQLite has to do this for each comparison. liteRust does it once for each row, when it writes the key, and then it compares only bytes. This is the only sort in which liteRust was faster than SQLite, by 7 to 17%, and it was so in all five runs.

**A sort that does not fit in memory still works, but it costs more.** With the note, the rows need 7 MB. The sorter may use 2 MB, so it writes sorted runs to a file and merges them.

**`LIMIT 10` makes the sort almost free.** The query needs the time of a scan, because the sorter drops every row that cannot be one of the first ten.

**An index makes the sort disappear.** With `LIMIT 10`, the query reads ten entries of the index and stops. It is about 100 times faster than the same query without an index.

## Groups

| Group 50,000 rows | liteRust | SQLite |
|---|---|---|
| `count(*)`, one group | 11.0 ms (7.7 to 12.0) | 5.5 ms (4.2 to 6.9) |
| `sum`, `min`, `max`, `avg`, one group | 14.4 ms (10.1 to 16.4) | 12.9 ms (7.4 to 13.8) |
| By city, 33 groups | 53.2 ms (40.3 to 60.6) | 31.0 ms (27.3 to 35.4) |
| By name, 50,000 groups | 100.1 ms (93.8 to 105.3) | 51.3 ms (43.6 to 57.7) |
| By city, with an index | 9.1 ms (6.9 to 12.4) | 4.3 ms (3.0 to 4.6) |

**One group needs no sort.** The program goes through the rows once and keeps a few numbers.

**Many groups cost a sort.** "By city" has to bring the rows of each city together first. With an index on the city, the rows already come in this order, and the time falls from 53 ms to 9 ms. This index also contains everything that the query needs, so the table is not used at all.

**50,000 groups are the worst case.** Each group has only one row, so the program starts and finishes a group for every row. Here liteRust needs almost twice as long as SQLite.

## Joins

| Join people with their visits | liteRust | SQLite |
|---|---|---|
| Visits of one person, two indexes | 279.3 µs (205.8 to 667.8) | 108.3 µs (65.6 to 179.8) |
| The same, but the loop over the visits is outside | 867.2 ms (802.6 to 910.8) | 820.6 ms (777.5 to 1043.2) |
| Visits of one person, no index on visits | 946.0 ms (905.0 to 983.7) | 891.5 ms (863.1 to 1028.8) |
| The same, after `ANALYZE` | 26.1 ms (24.0 to 30.7) | 10.4 ms (8.3 to 10.7) |
| All 100,000 visits, each with its person | 911.3 ms (899.1 to 961.5) | 830.8 ms (776.6 to 868.8) |
| Number of visits for each city, the largest first | 928.9 ms (887.7 to 995.3) | 850.4 ms (815.4 to 892.7) |

**The order of the loops decides.** The first two rows are the same question with the same indexes. If the loop over the people is outside, the program finds one person and then the two visits of this person. If the loop over the visits is outside, it looks up a person 100,000 times. That takes about 3,000 times as long, and SQLite loses even more.

**A planner can only choose well if it knows the data.** Without an index on the visits, one table must be read completely. Both planners first choose the wrong outer loop. After `ANALYZE`, they know how many rows each table has, and both turn the loops around. For liteRust, this changes 946 ms to 26 ms.

**In the big joins, the small cache decides.** The visits are in a mixed order, so each visit needs a page from another place of the `people` table. This table has 1,225 pages, and the cache has only room for about 500. So liteRust reads 95,908 pages from the file for 100,000 visits. SQLite has the same cache size and the same problem. I gave SQLite a cache of 20 MB as a test, and its time for this join fell from 704 ms to 57 ms. So the gap of about 10% says little about the two engines. It mostly shows how long 100,000 small reads take.

## `CREATE INDEX`

| 50,000 rows | Step 9b | Step 10 | SQLite |
|---|---|---|---|
| `CREATE INDEX` on the name | 494 ms (373 to 1088) | 78.9 ms (59.4 to 129.4) | 39.2 ms (36.8 to 45.0) |

Until now, `CREATE INDEX` put each name into the tree on its own, in the order of the table. The names come in a mixed order, so each one goes to another page. That used 187,413 pages. Now the sorter brings the names into order first, and the tree is then built from left to right. That uses 1,482 pages. [Lesson 10](../lessons/10-sort-group-and-join.md) explains how.

## What got slower

When I made the [progress table](README.md#progress) for step 10, all short searches needed a little more time than in step 9b. The ranges overlapped, so I compared the two versions directly. A small extra program contains both of them. It runs 25 queries with one version, then the same 25 with the other one, and repeats this 600 times. The table shows the median for one query, with the middle half of the rounds in parentheses.

| Search in 50,000 rows | Step 9b | Step 10 |
|---|---|---|
| One id, in a transaction | 26.1 µs (20.0 to 30.9) | 32.2 µs (24.3 to 35.8) |
| One name with an index, in a transaction | 32.7 µs (23.7 to 38.2) | 37.5 µs (27.7 to 43.3) |
| One id | 184 µs (145 to 230) | 188 µs (150 to 234) |
| One name with an index | 208 µs (179 to 232) | 209 µs (181 to 236) |

**Each short query needs 5 to 8 µs more.** A second run showed the same. You can only see it inside of a transaction. Outside, each query also opens, locks, and checks the files, and that costs much more.

The search itself has not changed. The extra time comes before it. The planner now thinks about several tables, several orders of the loops, and the order of the rows. For these queries, it needs 2 to 3 µs, even if there is only one table and one good way. The rest is spread over the other new preparation.

SQLite has the same problem and a shortcut for it. Its function `whereShortCut` looks for a query with one table and a fixed value for a unique key. In this case, it takes this way and skips the big planner. liteRust has no such shortcut yet.

## How far you can trust the numbers

- The computer was not quiet. Compare numbers only within one table, and look at the ranges.
- The files are in the cache of the operating system, and every sort here needs only a few megabytes. A sort of many gigabytes would mostly wait for the disk.
- The program reads each row, but it does not print it. A shell would need more time for the output than for some of these queries.
