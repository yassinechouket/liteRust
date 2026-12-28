# Lesson 9b. Make it faster

After this lesson, you can find out why a program is slow, and prove that a change made it faster.

This step adds nothing that a user can see. The same queries return the same rows in less time. It is an extra step between 9 and 10, because the [benchmark of step 9](../benchmarks/step-09-indexes.md) showed that SQLite scans a table 6 times faster.

| File | Job |
|------|-----|
| [`src/format/record.rs`](../../src/format/record.rs) | `Fields` finds the values in a record, and `Field::value` decodes one of them |
| [`src/vdbe/current.rs`](../../src/vdbe/current.rs) | Remembers the fields of the record under a cursor |
| [`src/value.rs`](../../src/value.rs) | `ValueRef`, a value that stays on its page |
| [`src/value/compare.rs`](../../src/value/compare.rs) | Compares an entry with a key, without copies |
| [`benches/indexes.rs`](../../benches/indexes.rs) | The benchmark |
| [`labs/lesson09b_lazy.py`](../../labs/lesson09b_lazy.py) | Counts the work of a scan, before and after |

## The result

| Task with 50,000 rows | Before | After | SQLite |
|---|---|---|---|
| Find one name without an index | 55.0 ms | 21.6 ms | 7.1 ms |
| Read 40,000 names through an index | 345 ms | 291 ms | 157 ms |
| Insert one row, with three indexes | 67.4 µs | 43.8 µs | 42.7 µs |
| `CREATE INDEX` | 1,000 ms | 520 ms | 75 ms |

SQLite is still faster. But a scan is now 3 times slower than in SQLite, and not 7 times.

## The method

1. **Measure first.** Without a number from before, you cannot know whether a change helped.
2. **Find the limit.** A profiler shows where the time goes. Change that part and nothing else.
3. **Change one thing, and measure again.** With three changes at once, you do not know which one helped.
4. **Remove what does not help.** Every change makes the code a little harder to read, so it must earn its place.

A **profiler** stops the program about 2,000 times per second and writes down which function is running. If a function appears in 8% of the samples, it uses about 8% of the time. I used `perf` on Linux:

```console
perf record -F 2000 ./program
perf report
```

These were the first functions for a scan with the old code:

```text
 8.47%  malloc
 7.02%  record::decode
 5.24%  str::from_utf8
 4.79%  Machine::run_to_row
 4.18%  drop_glue::<Error>
 3.71%  free
```

There is no single slow function. But `malloc`, `decode`, `from_utf8`, and `free` belong together. They all make values from the bytes of a row.

## Change 1. Decode only what the query reads

The old cursor decoded a whole row when the program read its first column. Look at this query:

```sql
SELECT note FROM people WHERE name = 'person 04242';
```

It needs the name of each row, but the note of only one row. The old code made 50,000 notes and threw 49,999 of them away.

The record format has an answer to this. All types are in the header, and each type says how long its value is. So a reader can add the lengths and find the place of a value without looking at the value:

```text
header                      body
[6] [0] [37] [29] [149]     person 04242 | city 124 | some longer text ...
     id name city  note     ^ 0            ^ 12       ^ 20
```

The type 37 is a text with (37 - 13) / 2 = 12 bytes. The id is NULL here, because it is the rowid of the row.

Now there are two parts:

- `Fields` reads the header once per row, and writes down the type and the start of each value.
- `Field::value` decodes one value, when a `Column` instruction asks for it.

The lab counts the difference. It needs the database from lesson 9, without an index:

```console
python labs/lesson09_people.py labs/people.db
python labs/lesson09b_lazy.py labs/people.db
```

```text
50,000 rows, 1 found

                    whole rows  on request
values decoded         200,000      50,001
bytes copied         9,026,000     600,068
texts allocated        200,000           2
```

### Do not copy, borrow

The old code also copied each record from its page before it decoded it. Most copies were useless, because the page stays in memory while the cursor is on it.

- `read_record` now returns a `Cow<[u8]>`. The name means "clone on write", but here it only says: this is either borrowed or owned. A normal record is borrowed from the page. A record with overflow pages is in several pieces, so its parts must be joined in new memory.
- `ValueRef<'a>` is a `Value` whose text is a `&'a str`. The lifetime `'a` belongs to the page. If somebody tried to keep such a text after the cursor moves, the program would not compile. In C, this mistake is a famous source of crashes.

### Compare without decoding

A search in an index compares the key with 7 or 8 entries on each page. The old code decoded each entry completely, with two or more allocations. The new `KeyOrder::compare` takes the values of the entry from an iterator, and stops at the first difference:

```rust
let Some(value) = entry.next() else {
    return Ok(Ordering::Less); // a damaged entry can be too short
};
```

An iterator in Rust is lazy: a value that nobody asks for is never calculated. This is why inserts are faster too. Each index needs a search for each new row.

### What is different for a user

A text that is not valid UTF-8 now stops only the queries that read it. Before, it stopped every query that touched the row. SQLite never checks this, so we are a bit closer to it now.

## Change 2. Do not create errors that nobody needs

After change 1, `drop_glue::<Error>` was near the top of the profiles, although there was no error at all. The reason was this pattern:

```rust
varint::read(bytes).ok_or(CUT_SHORT)?
```

A function calculates its arguments before the call. So `ok_or` gets a finished error each time, and must throw it away when there is a value. `Error` can hold a `String` or an I/O error, so Rust has to check whether there is memory to free. That is cheap, but it happened several times for each value of each row. `ok_or_else` takes a closure, and creates the error only when it is needed:

```rust
varint::read(bytes).ok_or_else(|| CUT_SHORT)?
```

Clippy says that this closure is unnecessary, and usually it is right. `Cargo.toml` turns this lint off and says why.

**The same change had no measurable effect at first.** I tried it before change 1, and the times were within the noise. After change 1, it saved about 10%. Its cost was the same, but the whole became smaller. This is Amdahl's law: a part that takes 5% of the time can save at most 5%, until you have removed the rest.

## Change 3. Use the memory again

The scan still allocated a new text for each name, and freed the old text in the same register. Now `Value::assign` keeps the memory of the old text:

```rust
(Self::Text(text), ValueRef::Text(new)) => {
    text.clear();
    text.push_str(new);
}
```

`clear` sets the length to 0, but the `String` keeps its capacity. After the longest name, a scan does not allocate for names any more.

## What each change saved

| Task | Before | Change 1 | Change 2 | Change 3 |
|---|---|---|---|---|
| Find one name with a scan | 31.5 ms | 19.2 ms | 17.1 ms | 12.3 ms |
| Read all columns of all rows | 47.9 ms | 38.3 ms | 34.2 ms | 27.6 ms |
| Read 40,000 names through an index | 374 ms | 354 ms | 314 ms | 267 ms |
| `CREATE INDEX` | 698 ms | 508 ms | 455 ms | 462 ms |
| Find one name with an index | 123 µs | 122 µs | 124 µs | 124 µs |

This is the median of 7 runs, and the four programs ran in turns. The [benchmark page](../benchmarks/step-09b-performance.md#what-each-change-saved) has the ranges. The numbers are lower than in the first table, because this smaller program takes the fastest of several rounds and keeps one transaction open for the scans.

The last row did not change at all. The next section explains why.

## What did not work

**Keep the list of tables in memory.** This was my own guess about short queries: liteRust reads `sqlite_schema` again for each query. I measured the parts of one short query in the program of step 9, and I was wrong:

| Part of the query | Time |
|---|---|
| Open, lock, and check the files | about 95 µs |
| Search in the index, and read the row | 23 to 35 µs |
| Compile, including the list of tables | about 10 µs |
| Only the list of tables | 1.8 µs |

A cache for the list would save 1 to 2%, and it would need a rule for the moment when it is out of date. The real cost is outside of our program: on this Windows computer, opening and closing one file takes 39 µs. SQLite keeps the log open and does not have this cost. With `BEGIN`, we also pay it only once.

**Do not look for a journal while the log is there.** At each start of a query, liteRust looks for a `-journal` file. A crashed SQLite can leave one behind, with the old pages of a transaction that was not finished. I skipped this check while the known log was still there, because SQLite skips it too. A short query went from 132 to 110 µs, and all tests passed.

But it was wrong, and an independent review found the case:

1. SQLite has the database open in its older mode, and is in the middle of a read transaction.
2. liteRust saves its first change and creates the log. SQLite does not look for a log again before its transaction ends.
3. SQLite makes a change, uses a journal, and crashes. Now both files are there.

liteRust then showed 476 rows of a transaction that was never committed. It could even lose its own commit. SQLite may skip the check, because it needs an exclusive lock to change the mode. We did not have this lock, so the reason why SQLite is right was missing. I removed the change. The new test `a_known_log_does_not_hide_a_new_journal` describes the danger.

**A faster program can be wrong in a way that no benchmark shows.** If you copy a shortcut, copy the condition that makes it safe as well.

## How to trust a number

- **Compare two programs in turns.** Other programs and the temperature of the processor change with time. If you first measure A seven times and then B seven times, you may measure the afternoon.
- **Show the range and not only the median.** If the ranges of two programs overlap a lot, the difference may be noise.
- **Check the answer.** Our benchmark compares the rows with SQLite after each round. A fast wrong answer is worth nothing.
- **Check that the work really happened.** I nearly removed a good function because of this one. In one measurement, change 3 saved nothing. I had just moved some code into a small function, so I blamed that function, and even wrote a comment about it. In fact, my script had copied the files with their old dates. Cargo saw no new file and did not build. I had compared change 2 with itself. The two programs had the same checksum, which takes a second to test.

## How this step is tested

The tests of the earlier steps do most of the work, because no result may change. All of them pass after each of the three changes. New are:

| Test | What it proves |
|------|----------------|
| `a_damaged_text_only_stops_queries_that_read_it` | A value is decoded only when the query needs it |
| `a_comparison_stops_at_the_first_difference` | The values after it are not even looked at |
| `a_known_log_does_not_hide_a_new_journal` | The shortcut from above does not come back |
| `a_change_notices_the_wrong_index` | Now also if the search ends on the entry of another row |

**Planted bugs.** I put 17 small mistakes into the new code, one at a time. The tests missed two at first: a search that accepts the entry of another row, and an entry that is too short. The second and the last test of the table now notice them.

**An independent review** ran the old and the new code on 4,701 damaged databases. There was no crash and no different result, except where the new code reads less. It also found the journal problem, and an older one: liteRust created its first log without an exclusive lock. This is fixed now, and [lesson 8](08-transactions-and-recovery.md#the-first-log) explains it. We still look for a journal each time, because on Linux and macOS, SQLite does not see our locks.

## What is missing

- **Prepared statements.** SQLite can compile a query once and run it many times. For a search by id in a transaction, compiling takes most of our time.
- **Open files.** Keeping the log open would save a good part of the 95 µs. But another program can delete the log and create a new one, and we would read the old one for ever. SQLite prevents this with a lock that each connection keeps as long as it is open. [Lesson 12b](12b-faster-commits.md) finds another way.
- **Sorting for `CREATE INDEX`.** We still search the place of each entry from the root. Step 10 builds the sorter.
- **A part of a long record.** If one value is on overflow pages, we join the whole record, also for a short value at its start.

## Compare with Turso

- **`ValueRef`** in [`core/types.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/types.rs) has the same job as ours.
- **`op_column_fetch_overflowing`** in [`core/vdbe/execute.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/vdbe/execute.rs) reads only the overflow pages of the value that the query wants. It is marked `#[cold]`, so that the compiler makes the usual case fast.
- **`RecordCompare`** goes one step further than our comparison. If the first value of a key is an integer or a text, Turso chooses a special function for it once, and uses that for the whole search. SQLite has the same trick.

## Exercises

1. The table has the columns `(id, name, city, note)`. Which query gains more from change 1, `SELECT * FROM people` or `SELECT id FROM people`?

	<details><summary>Answer</summary>

	The second one. It reads no value of the record at all, because the id is the rowid. The first one needs every value, so it only saves the copy of the record.

	</details>

2. Each change is one commit. Measure them on your own computer:

	```console
	git log --oneline step-09-indexes..step-09b-performance
	git checkout COMMIT
	cargo bench --bench indexes -- searches
	```

	<details><summary>Answer</summary>

	Your times are different, but the scans should become faster in the same order. If a step seems to do nothing, first look at the ranges, and then check that Cargo has built the program again.

	</details>

3. A function takes 20% of the time, and you make it 10 times faster. How much faster is the whole program?

	<details><summary>Answer</summary>

	The function now takes 2% of the old time, so the program needs 82% of it, and is about 1.2 times faster. Even if the function took no time at all, it would be 1.25 times.

	</details>

4. Why does `Value::assign` not keep the memory of a blob or of a text that is replaced by a number?

	<details><summary>Answer</summary>

	For a blob, it could, with the same three lines. Nobody has measured a query with many blobs yet, so there is no reason for more code. A number does not have a place for the memory: a `Value` is either a text or an integer. To keep it, each register would need a buffer next to its value. Turso does something like this for blobs.

	</details>

5. Change `ok_or_else` back to `ok_or` in `src/format/cell.rs`, and run the profiler or the benchmark. Then do the same with an error type that has only `&'static str` in it. What do you expect?

	<details><summary>Answer</summary>

	Without a `String` or an I/O error inside, `Error` has no memory to free. Then Rust does not need `drop_glue`, and `ok_or` should cost almost nothing. The type decides whether the pattern is expensive.

	</details>

## Read more

- [The Rust Performance Book](https://nnethercote.github.io/perf-book/), with chapters about profiling and heap allocations
- [Perf examples](https://www.brendangregg.com/perf.html) by Brendan Gregg
- [The record format](https://www.sqlite.org/fileformat2.html#record_format) of SQLite
- [35% faster than the filesystem](https://www.sqlite.org/fasterthanfs.html), about the price of opening files
