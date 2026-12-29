# Benchmark of the check in the log

[All benchmarks](README.md)

While liteRust reads, SQLite can write over old frames of the log. So after each page that liteRust reads from there, it now looks at the header of the log again, and calculates the checksum of the page. This needs about 5 µs for a page of 4 KB. If only liteRust uses the file, a short query needs the same time as before.

[Lesson 8](../lessons/08-transactions-and-recovery.md#when-sqlite-starts-the-log-again) explains why the check is necessary. This page answers what it costs.

## Before and after

One program has the code from before the change and the code after it. Both take turns, 41 rounds, on the same files. The numbers are the median, with the fastest and the slowest round in parentheses.

**A scan is the worst case.** The table has 20,000 rows on 1,825 pages. All of them are in the log, and the cache is empty at the start of each scan:

| Scan with all pages from the log | Before | After |
|---|---|---|
| SQLite has the file open | 16.2 ms (11.4 to 19.4) | 25.8 ms (19.6 to 30.4) |
| Nobody else has it open | 17.6 ms (12.4 to 20.5) | 26.1 ms (18.8 to 32.7) |

So such a scan needs 1.5 to 1.6 times as long. I ran the whole program three times. The difference between the medians was always 8.5 to 10.3 ms for 1,825 pages, or 4.6 to 5.7 µs for each page. It has two parts:

- **The checksum.** It has 1,024 steps for a page, and each step needs the result of the one before, so the processor cannot do them at the same time. A version with only this part needed 1.6 to 2.0 µs more for each page.
- **The header of the log.** These are only 32 bytes, but liteRust must ask the operating system for them each time. This is the rest, about 3 µs.

**Most reads do not pay this.** A page in the cache is not checked again, and a page from the database file is not checked at all. The log usually has at most about 1,000 frames, because then a checkpoint empties it. So a connection that reads the whole log once needs about 5 ms more for all checks together.

**The start of a transaction** changed too, because liteRust now looks at the list of SQLite before and after it reads the log:

| Read one row by its id | Before | After |
|---|---|---|
| Only liteRust uses the file, after a commit | 93 µs (69 to 159) | 92 µs (64 to 388) |
| SQLite has the file open | 233 µs (175 to 313) | 247 µs (205 to 384) |
| SQLite has written the log, and nobody has it open | 206 µs (171 to 286) | 243 µs (150 to 509) |

In the first line, liteRust [keeps the log open](step-12b-faster-commits.md) and does not need the list. This is the usual case. In the other two, it opens the log and the list each time, so the query needs more than twice as long, with the old code too.

## Why not only when SQLite is there?

If nobody else has the file open, nobody writes over old frames on Windows, and we could leave out the check. I did not do this, for two reasons. The rule "every page from the log is checked" is easy to understand and to test. And on Linux and macOS, SQLite does not see our locks, so it can come at any time.

Real SQLite does not need this check at all. Its readers lock the log, so nobody writes over the frames that they need.

## What these numbers do not show

- The numbers are from 2026-12-29: Windows 11, Intel Core i5-11400H with 6 cores, Rust 1.100.1, SQLite from `rusqlite` 0.44. Other programs used between 40% and 46% of the processor, so the times are longer than in the other benchmarks. Compare only the two columns.
- All pages were in the memory of the operating system. If they come from the SSD, a page needs much longer, and the check is a smaller part of it.
