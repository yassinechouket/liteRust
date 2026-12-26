# Lesson 9. Indexes and the planner

After this lesson, you can explain why an index makes one query fast and another one slow, and how a database chooses between them.

liteRust now has `CREATE INDEX`, `DROP INDEX`, `UNIQUE`, `PRIMARY KEY` for every type, `ANALYZE`, and `EXPLAIN QUERY PLAN`.

| File | Job |
|------|-----|
| [`src/btree/index.rs`](../../src/btree/index.rs) | Search, scan, insert, and delete in an index tree |
| [`src/value/compare.rs`](../../src/value/compare.rs) | Compares keys that have more than one column |
| [`src/compile/index.rs`](../../src/compile/index.rs) | Reads which columns an index has |
| [`src/compile/plan.rs`](../../src/compile/plan.rs) | The planner: finds the possible ways, and takes the cheapest one |
| [`src/compile/change.rs`](../../src/compile/change.rs) | Now changes all indexes together with their table |
| [`src/compile/create.rs`](../../src/compile/create.rs) | `CREATE INDEX`, `DROP INDEX`, and `ANALYZE` |
| [`tests/integration/index.rs`](../../tests/integration/index.rs) | Compares rows, plans, and files with SQLite |
| [`labs/lesson09_keys.py`](../../labs/lesson09_keys.py) | Shows which rows are neighbours, and what a search costs |

## Try it first

Make a database with 50,000 people, and open it:

```console
cargo build
python labs/lesson09_people.py labs/people.db
cargo run -- labs/people.db
```

`.stats on` shows how many pages a statement uses. We look for one person:

```text
literust> .stats on
literust> SELECT id, city FROM people WHERE name = 'person 04242';
44318|city 124
pages: 1225 used, 1225 read from the files
literust> EXPLAIN QUERY PLAN SELECT id, city FROM people WHERE name = 'person 04242';
QUERY PLAN
`--SCAN people
pages: 1 used, 1 read from the files
```

For one row, the machine looked at every page of the table. Now with an index:

```text
literust> CREATE INDEX by_name ON people(name);
pages: 1482 used, 1226 read from the files
literust> SELECT id, city FROM people WHERE name = 'person 04242';
44318|city 124
pages: 7 used, 2 read from the files
literust> EXPLAIN QUERY PLAN SELECT id, city FROM people WHERE name = 'person 04242';
QUERY PLAN
`--SEARCH people USING INDEX by_name (name=?)
pages: 1 used, 0 read from the files
```

The query needs 7 pages and not 1,225. One of them has the schema. Three are on the way from the root of the index to the entry, and three on the way from the root of the table to the row.

We did not change the query. **SQL says what you want, and the planner decides how to get it.** This is why you can add an index years later without a change in any program.

## An index is a second tree

The tree of the table is sorted by rowid. To find a name there, you must look at every row. An index is a second tree, which is sorted by the name:

```text
table people                          index by_name
rowid   name          city            name          rowid
1       person 07919  city 1          person 00000  50000
2       person 15838  city 4          person 00001  17679
3       person 23757  city 9          person 00002  35358
```

An entry has the indexed columns and then the rowid. It has the format of a row from [lesson 1](01-bytes-on-disk.md), a record. A search has two parts: find the entry, take its rowid, and find the row in the table. `dump` shows the entries:

```console
cargo run -- dump labs/people.db by_name
```

The rowid at the end has a second job. Two people can have the same name, but no two entries are equal, because their rowids are different. So every entry has exactly one right place, and we can find the entry of one row to delete it.

### What is different from a table tree

In a table tree, an interior page has only rowids that show the way. All rows are on the leaves. In an index tree, **interior pages hold real entries that are nowhere else**:

```text
                  [ (Bob, 7) | (Eve, 2) ]                interior page
                 /           |           \
   [ (Ada, 1) (Ada, 9) ] [ (Dan, 4) ] [ (Max, 3) ]       leaf pages
```

A copy in the leaves would waste space, because a key can be a long text. This has three results:

- **A scan** must stop on the interior pages too. After `(Ada, 9)`, it goes up to `(Bob, 7)`, and then down to `(Dan, 4)`.
- **A search** can end before it reaches a leaf.
- **A delete** on an interior page leaves a hole between two children. We fill it with the largest entry of the left child, which is always on a leaf. Then we delete the original there. So only leaves really lose a cell, and the balancing from [lesson 4](04-write-a-b-tree.md) can do the rest.

Balancing itself is the same algorithm for both trees. There is one difference. When a page splits, a table tree copies a rowid to the parent, and an index tree moves an entry there.

At least four entries must fit on one page. Longer entries go to overflow pages, much earlier than the rows of a table. With one or two entries per page, the tree would be deep, and each level costs one page read.

## Algorithm 1. Compare keys with many columns

An index can have more than one column, such as `CREATE INDEX i ON people(city, name)`. The rule is the one of a phone book: compare the first column, and look at the next one only if they are equal.

Each column has its own rules. With `COLLATE NOCASE`, `Ada` is equal to `ada`. With `DESC`, the result is turned around. `KeyOrder` holds the rules, and `KeyOrder::compare` uses them for everything. It gets the values of an entry and a key, and says which one comes first.

The trick is that the key can be shorter than the entry. Then only its columns count. The key `('Oslo')` is equal to all entries of Oslo. So the same function finds one entry, or the first one of many.

## Algorithm 2. Range search

All rows of a range are neighbours in a sorted list. So a search needs only two steps: jump to the first one, and walk until the range ends. Run the lab, which has eight people:

```console
python labs/lesson09_keys.py
```

```text
the index on (city, name):
  Bern Ada  Bern Dan  Oslo Ben  Oslo Dan  Oslo Fay  Rome Ada  Rome Cem  Rome Eva
  ........  ........  ########  ########  ########  ........  ........  ........  city = 'Oslo': one range
  ........  ........  ........  ########  ########  ........  ........  ........  city = 'Oslo' AND name > 'C': one range
  ........  ........  ########  ########  ########  ########  ########  ########  city > 'C': one range
  ........  ########  ........  ########  ########  ........  ########  ########  name > 'C': gaps

a table with 50,000 rows, where a scan costs 150,000:
       1 matches: a search costs        20 -> search
     250 matches: a search costs     1,141 -> search
  12,500 matches: a search costs    56,266 -> search
  25,000 matches: a search costs   112,516 -> search
  40,000 matches: a search costs   180,016 -> scan
```

The last line of the first part is the most important one. An index on `(city, name)` does not help to find a name alone. The names are sorted only inside of each city. In a phone book, you cannot search by first name either.

This gives the rule for every index with many columns:

1. Take columns from the left as long as each has a fixed value (`=`).
2. The next column can have a range (`<`, `>`, `BETWEEN`).
3. All columns after that do not help with the search.

So put columns with `=` first, and the one with a range last. An index on `(a, b)` makes an index on `(a)` useless, because the longer one can do the same job.

In the bytecode, the two steps are two instructions. This is `EXPLAIN` for the query from the start:

```text
addr  opcode         operands
0     OpenRead       cursor 0 = table at page 2
1     OpenIndex      cursor 1 = index at page 1226
2     Load           r0 = 'person 04242'
3     ApplyAffinity  r0 as Text
4     JumpIfNull     if r0 is null goto 15
5     SeekIndex      cursor 1 to (r0), if none goto 15
6     JumpIfPast     if cursor 1 is after (r0) goto 15
7     FollowIndex    cursor 0 to the row of cursor 1
8     Column         r1 = cursor 0 column 1
9     Load           r2 = 'person 04242'
10    JumpIfCompare  if r1 <> r2 as texts or null goto 14
11    Rowid          r3 = cursor 0 rowid
12    Column         r4 = cursor 0 column 2
13    ResultRow      r3 to r4
14    Next           cursor 1 to the next row, if found goto 6
15    Halt
```

Address 5 jumps to the first entry, and address 6 is the end of the range. Addresses 8 to 10 test the whole `WHERE` again, although the index has done this already. SQLite leaves out this test. We keep it on purpose: **the index only suggests rows, and the `WHERE` decides.** If the planner starts a range too early or ends it too late, the query is only slower. The other direction is still dangerous. A range that is too short loses rows, and no test in the program can notice that.

NULL needs care. It is the smallest value, so the entries with NULL are at the start of the index. But `age < 5` is not true for NULL. So a range without a lower limit starts after the NULLs. And `name = NULL` is never true, so address 4 leaves at once.

### Covering indexes

If the query asks only for the id, the plan has one more word:

```text
literust> EXPLAIN QUERY PLAN SELECT id FROM people WHERE name = 'person 04242';
QUERY PLAN
`--SEARCH people USING COVERING INDEX by_name (name=?)
```

The entry has the name and the rowid, so the machine does not need the table at all. This saves the second search for every row. Even a full scan is faster with a covering index, because entries are smaller than rows, and more of them fit on a page.

You can see this in the results. Without `ORDER BY`, the rows come in the order of the tree that the planner chose. An index can change this order, so never depend on it.

## Algorithm 3. When is the index allowed?

An index can only help if its order fits the comparison. Both of these conditions look harmless, and neither can use a normal index on a text column:

- **`name = 'ada' COLLATE NOCASE`.** The index has `Ada` and `ada` in different places, because it is sorted by bytes. An index with `COLLATE NOCASE` works.
- **`name = 5 + 0` on a column that has numbers as text.** Which conversion comes first? [Lesson 6](06-the-bytecode-machine.md) had the rule of the affinity. If the comparison converts the column to a number, then `'5'`, `'05'`, and `'5.0'` are all equal to 5. In the index, they are in three places.

`Term::fits` has these two rules: the same collation, and an affinity that does not change the stored values. An expression such as `lower(name) = 'ada'` cannot use the index either. The index is sorted by `name`, and not by the result of a function.

The value on the other side must be the same for all rows. The machine calculates it once, before the loop. `a = b` cannot use an index, because `b` is different in each row.

## Algorithm 4. Which way is the cheapest?

Now there can be many ways for one query: a scan of the table, a search by rowid, and a search or a scan in each index. All of them are correct. The planner calculates a cost for each, and takes the lowest.

The unit is one comparison during a search. The numbers are those of SQLite, in a simpler form:

| Part | Cost |
|------|------|
| Find the first row or entry | log2(rows in the table) |
| Read a row | 3 |
| Read an entry | 3 × width of the entry / width of the row |
| Find the row of an entry in the table | 3 |

For our 50,000 people, a scan costs 150,000. A search with one match costs about 20. But each match in the index needs two reads, so with many matches, the search is more expensive than the scan. The lab shows this in its second part.

**How does the planner know the number of matches?** It does not. It has to guess before the query runs:

| Condition | The guess |
|-----------|-----------|
| `=` on all columns of a unique index | 1 row |
| `=` on the first column | 10 rows |
| `=` on two, three, four, five, or more columns | 9, 8, 7, 6, or 5 rows |
| One limit, such as `a > 5` | A quarter of the rows |
| Two limits | 1 of 64 rows |

These numbers look strange, and they are only experience. They say that somebody who creates an index probably has a reason.

Sometimes the guess is wrong. In our table, 80 % of all names are larger than `person 1`:

```text
literust> SELECT note FROM people WHERE name > 'person 1';
...
pages: 120204 used
literust> SELECT note FROM people WHERE name || '' > 'person 1';
...
pages: 1225 used
```

The first query uses the index, because the planner expects a quarter of the rows. It jumps through the table 40,000 times. The second query hides the column in an expression, so the planner has to scan, and this needs only 1 % of the page visits. **An index does not make everything faster.** SQLite makes the same choice here. In the [benchmark](../benchmarks/step-09-indexes.md), the way through the index takes 4 times as long as the scan.

### ANALYZE counts instead of guessing

`ANALYZE` reads every index once, and stores what it finds in a normal table:

```text
literust> CREATE INDEX by_city ON people(city);
literust> ANALYZE;
literust> SELECT * FROM sqlite_stat1;
people|by_city|50000 1516
people|by_name|50000 1
```

The first number is the number of rows. The second one says how many rows have the same value on average. An index with more columns has one more number for each. A name finds 1 row, but a city finds 1,516. If a query has a condition for both, the planner now takes the name.

Counting is one pass: compare each entry with the one before it. Because of the order, equal entries are neighbours, so a value that is different from the last one is new.

An average is not the whole truth. If half of all people live in one city, the average hides it. Newer versions of SQLite can also store examples of the values, in `sqlite_stat4`. The counts also get old. Nobody updates them after an `INSERT`, so you have to run `ANALYZE` again when the table is very different.

## Keep the index right

An index that does not fit its table is worse than no index. The query then gives wrong rows, and there is no error. So every change of a row also changes all indexes, in one transaction.

| Statement | In each index |
|-----------|---------------|
| `INSERT` | Add one entry |
| `DELETE` | Read the row first, then delete its entry |
| `UPDATE` | Delete the old entry and add the new one, but only if one of its columns changes |

A row does not know where its entries are. To delete an entry, we need its complete key, so we have to read the old values before they are gone.

This is the price of an index. With five indexes, an `INSERT` changes six trees. An index that no query uses only costs time and space.

### UNIQUE is an index

`UNIQUE` says that no two rows have the same value. Without an index, each `INSERT` would need a scan. So SQLite creates an index for every `UNIQUE`, and also for a `PRIMARY KEY` that is not the rowid. It has a name like `sqlite_autoindex_users_1`. If you add your own index on such a column, you have two that are the same.

The order of the steps matters. First, the program checks all rules and all unique indexes. Only then does it change the first tree. So `OR IGNORE` can skip a row without a trace. `JumpIfUnique` searches for the key without the rowid at its end. NULL is never equal to NULL, so many rows can have NULL in a `UNIQUE` column.

`OR REPLACE` deletes the row that is in the way, together with its entries in all indexes. One new row can replace several old ones, one for each unique index. This is also the reason for a check from [lesson 7](07-change-data-with-sql.md) that looked useless then: the second pass of an `UPDATE` tests whether the row still exists, because an earlier `OR REPLACE` can have deleted it.

### The two passes sort their list

An `UPDATE` first collects rowids, and now they can come from an index, in the order of the names. The second pass would jump back and forth in the table. So we sort the list. Then rows on the same page come one after the other.

## Rust ideas in this step

**A closure for the middle of a loop.** `for_each_row` writes the start and the end of the loop, for all three ways to find a row. The caller gives the body as an `impl FnOnce(&mut Self, Label)`. `SELECT`, `UPDATE`, and `DELETE` use it, and none of them knows which way the planner chose.

**An enum says where a value is.** `Row::Cursor` is a row of the table, `Row::Entry` is an entry of a covering index, and `Row::Registers` is a new row. The code for expressions asks for a column, and does not care which one it is. `Row::Nowhere` is a table whose names are known, but which has no current row yet.

**`Rc` for shared rules.** Many instructions could need the order of the same index. `Rc<KeyOrder>` is a pointer with a counter, so the program and the cursor share one value.

**`Option::or` for a preference.** `equal.or(lower)` is the fixed value if there is one, or else the lower limit. A loop by rowid starts there, whichever it is.

**`f64` is not `Ord`.** NaN has no order, so Rust does not let you call `min` on a list of `f64`. The planner compares the costs with `<` in a loop. The first of two equal costs wins.

## How this step is tested

**The main test** is the goal of this step in code. It fills a table with random values, creates random indexes, and runs 3,000 random queries. Each query runs three times: in liteRust with the indexes, in liteRust without them, and in SQLite. All three must return the same rows. The test also compares our plan with the plan of SQLite. At least 90% must be equal, word for word.

The second large test changes tables with random indexes. After each script, SQLite runs `PRAGMA integrity_check` on our file. It reads every index and every table, and reports each entry that is missing or that should not be there.

| Test | What it proves |
|------|----------------|
| `searches_find_the_same_rows_as_scans` | The first half of the goal: an index changes the plan, but not the result |
| `an_index_saves_most_of_the_page_reads` | The second half of the goal: fewer pages |
| `random_changes_keep_every_index_complete` | 7,200 random statements, with `UNIQUE`, `OR REPLACE`, and `ANALYZE`, give the same tables, indexes, and errors as in SQLite |
| `searches_convert_values_like_comparisons` | A text column compared with a number does not use its index, and large integers lose no digits |
| `an_index_never_brings_an_error` | A value that can fail does not become part of a search |
| `a_change_notices_the_wrong_index` | An entry that should exist is missing, and the change stops |
| `dropping_an_index_forgets_its_statistics` | No numbers of an old index stay for a new one with the same name |
| `plans_have_the_words_of_sqlite` | `EXPLAIN QUERY PLAN` for 32 statements |
| `analyze_counts_like_sqlite` | The same numbers in `sqlite_stat1` |
| `definitions_have_the_same_mistakes_as_in_sqlite` | The same errors for a wrong `CREATE INDEX` or `DROP INDEX` |
| `a_broken_rule_names_the_index_that_sqlite_names` | If a row breaks two rules, both engines report the same one |
| `deleted_entries_give_their_pages_back` | No page is lost, also with overflow pages |
| `unknown_kinds_of_indexes_only_stop_changes` | We read a table with a partial index, but we do not change it |
| `old_files_have_no_descending_indexes` | The special case of old files with `DESC` |
| `damaged_indexes_never_cause_a_panic` | 1,500 files with random damage |
| `a_cursor_walks_over_the_entries_of_an_index` | The public API for index trees |

**What the comparison found.** SQLite makes a list of the rowids in the first pass of an `UPDATE`, and sorts it before the second pass. I had not sorted it. Without `UNIQUE`, nobody can see this. With it, the order decides which row is the first with a conflict, so the error message named another row. The planner also had a wrong width for tables with an `INTEGER PRIMARY KEY`, so it chose covering indexes too often. Both mistakes were invisible in the rows of a query. I only found them because the tests also compare messages and plans.

**Planted bugs.** I put 73 small mistakes into the code, one at a time. At first, the tests missed 17 of the first 65. Nine of these were real gaps, and new tests now notice them. For example, no test compared a text column with a number, so an index in the wrong order would have lost rows. The other eight change no result. Six of them make a search return too many rows, and the `WHERE` removes them. This shows the rule from above at work: the index only suggests rows. The last two skip a shortcut and a safety net.

**An independent review.** A second reviewer compared about 700 random databases with SQLite, and changed about 1,400 damaged files. They found no lost row and no wrong index. But they found this:

- **An index could turn an answer into an error.** `WHERE 0 AND a = abs(-9223372036854775808)` returns no rows, because `0 AND` skips the rest. But a search calculates its values before the loop, and `abs` of the smallest integer fails. SQLite has the same problem in a smaller form: `a = abs(...)` on an empty table is an error there, but only if `a` has an index. Now our planner does not use values that can fail.
- **A cursor stayed on an entry after an error.** This concerns only programs that use the cursor directly.
- **`DROP INDEX` left the examples of SQLite in `sqlite_stat4`.** A new index with the same name would have got the numbers of the old one.
- **`5 BETWEEN a AND 9` used no index**, although it means `a <= 5`.

## How fast is it?

The [benchmark of step 9](../benchmarks/step-09-indexes.md) has the times for searches and changes, with SQLite next to them. [Lesson 9b](09b-make-it-faster.md) then makes liteRust faster. The short version at the end of this step:

- With an index, a search for one name takes 0.16 ms and not 66 ms.
- The first index doubles the time of an `INSERT`.
- For 80% of the rows, the index is 4 times slower than a scan.
- Our `CREATE INDEX` is more than 13 times slower than the one of SQLite, which sorts first. [Lesson 10](10-sort-group-and-join.md) does this too.

## What is missing

- **`OR`, `IN`, and `LIKE` never use an index.** SQLite can search once for each side of an `OR`, and once for each value of an `IN`. For `name LIKE 'ada%'`, it can search the range from `ada` to `adb`.
- **Skip-scan.** After `ANALYZE`, SQLite can use an index on `(city, name)` for a name alone, if there are only a few cities. It searches once in each city.
- **The rowid as the last column of a range.** An index on `(a)` also sorts by rowid inside of each `a`. SQLite uses this for `a = 1 AND rowid > 5`, and we do not.
- **The conditions that the index has already tested.** We test them again.
- **Values that can fail**, such as `a = abs(-5)`. The review above explains why. SQLite does use the index.
- **One case of `ANALYZE`.** For a `PRIMARY KEY DESC` with several NULLs, our average is `2` and SQLite writes `1`.
- **Partial indexes** (`CREATE INDEX ... WHERE`) and **indexes on expressions**. liteRust can read a table that has one, but it cannot change it.
- **`ANALYZE` for one table**, and the examples in `sqlite_stat4`.
- **`REINDEX`, `DROP TABLE`, and `WITHOUT ROWID`.** The last one stores a whole table as an index tree.

## Compare with Turso

The planner of Turso is in [`core/translate/optimizer/`](https://github.com/tursodatabase/turso/tree/8f48234efdc304a38ef53735082b6666cbe9221c/core/translate/optimizer), which has a good description in `OPTIMIZER.md`.

- **`find_best_access_method_for_btree`** does the job of our `choose_path`. It tries each index of one table. With more tables, `compute_best_join_order` calls it for every order of the tables.
- **`estimate_cost_for_scan_or_seek`** is our `Path::cost`. The unit is different: 1.0 is one page read, and the work of the processor is a small number added to it. SQLite and liteRust count rows.
- **`CostModelParams`** has the guesses, such as `sel_range: 0.4`. With one limit, Turso expects 40 % of the rows, and SQLite 25 %. For a table without `ANALYZE`, it expects 1,000,000 rows, and SQLite 1,048,576.
- **`SeekGE`, `IdxGT`, `IdxInsert`, and `IdxDelete`** in `core/vdbe/insn.rs` have the names from SQLite. In our words, they are `SeekIndex`, `JumpIfPast`, `IndexInsert`, and `IndexDelete`.
- **`DeferredSeek`** is a better `FollowIndex`. It notes the rowid, but moves the table cursor only when somebody reads a column from there. If the `WHERE` fails on a column of the index, the table is never read.

## Exercises

1. There is an index on `(a, b, c)`. Which columns does the search use for `a = 1 AND c = 3`? And for `a = 1 AND b > 2 AND c = 3`?

	<details><summary>Answer</summary>

	Only `a` for the first one, because `b` has no value. For the second one, `a` and `b`. After a range, the next column is not sorted any more. Try it with `EXPLAIN QUERY PLAN`.

	</details>

2. Run these two queries in the shell of the last example, with `.stats on`, after the `CREATE INDEX` from the start. Why is the second one so much more expensive?

	```sql
	SELECT id FROM people WHERE name > 'person 1';
	SELECT note FROM people WHERE name > 'person 1';
	```

	<details><summary>Answer</summary>

	Both read the same 40,000 entries. The first query finds everything in the index, which is then a covering index, and uses 204 pages. The second one needs `note`, so it searches in the table 40,000 times, with three pages for each. This makes 120,204.

	</details>

3. Why does an index on a column with only two different values, such as `is_active`, usually not help?

	<details><summary>Answer</summary>

	Each value has about half of the rows. For each of them, the search needs the entry and the row, so it costs more than a scan. It does help if one value is very rare and you search for that one. But the average from `ANALYZE` cannot show this.

	</details>

4. In `store` in `src/compile/change.rs`, remove the call of `check_unique`. Then insert the same value twice into a `UNIQUE` column. Which program notices the damage?

	<details><summary>Answer</summary>

	liteRust notices nothing, because the rowids make the entries different. SQLite reports "non-unique entry in index" for `PRAGMA integrity_check`. A rule like `UNIQUE` is only a promise of the program that writes.

	</details>

5. At the end of this step, the `CREATE INDEX` from the start used 187,413 pages for a table of 1,225 pages. You see only 1,482, because of [step 10](10-sort-group-and-join.md). Where did they come from, and how can it be faster?

	<details><summary>Answer</summary>

	Each of the 50,000 rows needs its own search from the root of the index, with up to three pages, and the same pages are used again and again. SQLite first sorts all entries, and then appends each one at the end of the tree. Every page is then written once and is almost full.

	</details>

6. A program runs `UPDATE accounts SET money = money - 1 WHERE money > 0`, and there is an index on `money`. What would happen with only one pass, and why is there no problem?

	<details><summary>Answer</summary>

	The entry of the changed row moves to the left, and the scan goes to the right, so here it would work by chance. With `money + 1`, the entry moves to the right, the scan meets it again, and the money never stops growing. This is the Halloween problem from [lesson 7](07-change-data-with-sql.md), and it was first found with an index on salaries. The list of rowids solves it for both.

	</details>

## Read more

- [Query planning](https://www.sqlite.org/queryplanner.html) in the SQLite manual, which is the best introduction to indexes with many columns
- [The SQLite query optimizer](https://www.sqlite.org/optoverview.html), with everything that we left out
- [EXPLAIN QUERY PLAN](https://www.sqlite.org/eqp.html)
- [ANALYZE](https://www.sqlite.org/lang_analyze.html), and the [format of `sqlite_stat1`](https://www.sqlite.org/fileformat2.html#stat1tab)
- [Use the index, Luke](https://use-the-index-luke.com/), a free book about indexes for all databases
