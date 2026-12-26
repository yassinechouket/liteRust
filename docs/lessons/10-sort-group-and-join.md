# Lesson 10. Sort, group, and join

After this lesson, you can explain how a database sorts more rows than fit into memory, how it makes groups, and why the order of the tables in a join decides between milliseconds and minutes.

liteRust now has `ORDER BY`, `GROUP BY`, `HAVING`, eight aggregate functions, and inner joins with up to 64 tables.

| File | Job |
|------|-----|
| [`src/sorter.rs`](../../src/sorter.rs) | Collects rows, sorts them in memory, and writes sorted runs to a file |
| [`src/sorter/key.rs`](../../src/sorter/key.rs) | Encodes a key so that a comparison of bytes is enough |
| [`src/sorter/merge.rs`](../../src/sorter/merge.rs) | The file with the runs, and the merge of up to 16 of them |
| [`src/vdbe/aggregate.rs`](../../src/vdbe/aggregate.rs) | `count`, `sum`, `avg`, `total`, `min`, `max`, `group_concat`, and `string_agg` |
| [`src/compile/select.rs`](../../src/compile/select.rs) | The stations of a query, and what each name means |
| [`src/compile/aggregate.rs`](../../src/compile/aggregate.rs) | The program for groups |
| [`src/compile/plan.rs`](../../src/compile/plan.rs) | Now also chooses the order of the loops, and avoids sorts |
| [`src/btree/load.rs`](../../src/btree/load.rs) | Builds an index from sorted entries |
| [`tests/integration/select.rs`](../../tests/integration/select.rs) | Compares random queries with SQLite |
| [`labs/lesson10_sort.py`](../../labs/lesson10_sort.py) | Shows encoded keys, and counts the comparisons of a merge |
| [`labs/lesson10_joins.py`](../../labs/lesson10_joins.py) | Calculates the cost of every order of three tables |

## Try it first

Make the database of [lesson 9](09-indexes-and-the-planner.md) again, and open it:

```console
cargo build
python labs/lesson09_people.py labs/people.db
cargo run -- labs/people.db
```

Which cities have the most people?

```text
literust> .stats on
literust> SELECT city, count(*), min(name) FROM people GROUP BY city ORDER BY count(*) DESC, city LIMIT 3;
city 25|5000|person 00005
city 0|2500|person 00000
city 100|2500|person 00010
pages: 1225 used, 1225 read from the files
literust> EXPLAIN QUERY PLAN SELECT city, count(*), min(name) FROM people GROUP BY city ORDER BY count(*) DESC, city LIMIT 3;
QUERY PLAN
|--SCAN people
|--USE TEMP B-TREE FOR GROUP BY
`--USE TEMP B-TREE FOR ORDER BY
```

The query reads each page once. Then it sorts twice: first to bring the people of each city together, and then to put the cities in order. The words are those of SQLite. Neither SQLite nor liteRust really has a B-tree here. Both use a sorter, and SQLite has kept the old text.

Now a second table, with a visit for each person:

```text
literust> CREATE TABLE visits(id INTEGER PRIMARY KEY, person INTEGER, place TEXT);
literust> INSERT INTO visits SELECT id, id * 7919 % 50000 + 1, 'place ' || (id % 100) FROM people;
literust> CREATE INDEX by_name ON people(name);
literust> CREATE INDEX by_person ON visits(person);
literust> SELECT p.city, v.place FROM visits v JOIN people p ON v.person = p.id WHERE p.name = 'person 04242';
city 124|place 43
pages: 11 used, 5 read from the files
literust> SELECT p.city, v.place FROM visits v CROSS JOIN people p ON v.person = p.id WHERE p.name = 'person 04242';
city 124|place 43
pages: 150280 used, 50237 read from the files
```

Both queries ask for the same thing, and both write `visits` first. The first one uses 11 pages, and the second one 150,280. `CROSS JOIN` forbids the planner to change the order of the tables, so the second query starts with all visits.

## The stations of a query

A query is a line of stations. Each row goes through all of them, from left to right:

```text
FROM + WHERE ──► GROUP BY + HAVING ──► result columns ──► ORDER BY ──► OFFSET + LIMIT ──► row
 the loops        a sorter and           registers         a sorter
                  the aggregates
```

This order explains many rules of SQL. `WHERE` cannot use `count(*)`, because the groups do not exist yet. `HAVING` can, because it comes after them. `LIMIT` is last, so `LIMIT 3` with `ORDER BY` still has to look at all rows.

A sorter is a wall between two stations. Before it, one loop fills the sorter. After it, another loop reads it. No row can pass before the last one has arrived. So a query without a sorter shows its first row at once, and a query with one makes you wait. This is a good reason to avoid sorts, and the planner tries to.

## Algorithm 1. Sort more than fits into memory

A `Vec` in Rust can sort itself. But a table can be larger than the memory, and a database must not crash because of an `ORDER BY`. The solution is older than SQL. It is from the time of magnetic tapes: the **external merge sort**.

```text
rows ──► buffer in memory ──sort──► run 1 ─┐
             (full)       ──sort──► run 2 ─┼─ merge ──► sorted rows
                          ──sort──► run 3 ─┘
                                 temporary file
```

1. Collect rows in memory, until there are 2 MB of them.
2. Sort them, and write them to a temporary file. This sorted part is a **run**.
3. Start again with an empty buffer.
4. At the end, merge all runs into one.

A merge is cheap, because the smallest row of all must be the first row of one of the runs. So it needs only one row of each run in memory. We read 64 KB of each run at a time. Otherwise the disk would jump between the runs for every row.

If everything fits into the buffer, there is no file. This is the usual case.

### Too many runs

Each run needs its own 64 KB during the merge. With thousands of runs, we would have the old problem again. So a merge takes at most 16 runs. If there are more, we first merge groups of 16 into longer runs, and then those:

| Rows, with 100 bytes each for everything | Runs | Passes over the data |
|---|---:|---:|
| 10,000 | 0 | in memory |
| 320,000 | 16 | 1 merge |
| 5 million | 256 | 2 merges |
| 80 million | 4,096 | 3 merges |

Each pass makes 16 times more rows possible. So the number of passes grows very slowly, like the depth of a B-tree.

### A tournament finds the smallest row

Which of the 16 first rows is the smallest? A simple loop needs 15 comparisons for each row. A tournament needs 4. Each run plays against its neighbour, the winners play against each other, and so on:

```text
             3               place 1: the winner
        3         5          places 2 and 3
      7   3     9   5        places 4 to 7: the first rows of the runs
```

The winner leaves, and the next row of its run takes its place. Only the games on its way to the top can have a new result, so we play only those. The tree needs no pointers. The children of place `n` are at `2n` and `2n + 1`, in one `Vec`.

The first lab counts the comparisons:

```console
python labs/lesson10_sort.py
```

```text
10,000 rows, and memory for 1,000: 10 sorted runs
  sort the runs:              86,481 comparisons
  merge, look at all runs:    89,913 comparisons
  merge, tournament:          35,984 comparisons
```

### Equal rows keep their order

If two rows have the same key, the one that came first stays first. A sort with this promise is **stable**. SQL does not ask for it, but SQLite does it, and so our tests can compare every row. Two places are important: `sort_by` in Rust is stable, and in a tournament with a draw, the older run wins.

### `LIMIT` makes a sort cheap

`ORDER BY name LIMIT 10` does not need 50,000 sorted rows. When the buffer has 20 rows, we sort it and drop the last 10. Row 10 is now a border. A new row that is not smaller can never be in the result, so it does not even enter the buffer.

If these rows do not fit into the memory, the same rule works for the file. With twice as many rows as needed, we merge the runs, and drop half. SQLite has another way to the same goal. It keeps the rows in a small tree, and deletes the largest one for each new row.

## Algorithm 2. Keys that compare as bytes

SQL has many rules for the order of two values: NULL is first, numbers come before texts, `NOCASE` ignores the case, `DESC` turns everything around, and `NULLS LAST` moves only the NULLs. A sort of 50,000 rows needs about 700,000 comparisons. Each of them would have to look at the types and the rules again.

So we apply the rules only once, when a row arrives. The result is a list of bytes. **The order of the bytes is the order of the rows.** This is a **normalized key**:

```text
NULL    00                                         NULLS LAST: ff
1       01  bf f0 00 00 00 00 00 00  00 00         the number as a real, and the rest
'ab'    02  61 62  00 00                           the text, and its end
x'ab'   03  ab     00 00
```

Each detail has a reason:

- **The type is the first byte.** So all numbers come before all texts.
- **A text has an end, `00 00`.** Look at the pairs `('a', 'z')` and `('ab', 'a')`. Without an end, the keys are `a z` and `a b a`, and the wrong one is smaller. With it, `00` is compared with `b`. A real zero byte inside of the text becomes `00 ff`, so that it is not the end.
- **A real number is almost sorted already.** Its bits are the sign, the exponent, and the digits, in the order of their importance. Only the sign is wrong, because 1 means negative. So we turn it around. For negative numbers, we turn all bits around, because -2 is smaller than -1.
- **An integer and a real must be comparable**, because `1 < 1.5 < 2`. But a real has only 53 bits for its digits. 9,007,199,254,740,992 and the next integer have the same real. So the key has two parts: the next smaller real, and the rest.
- **For `DESC`, every bit is turned around.** The largest key is then the smallest. NULL stays out of this, because `NULLS FIRST` decides about it.

The comparison itself is now `memcmp`, one of the fastest functions of a computer. In addition, each row keeps the first 8 bytes of its key as a number. If they are different, the comparison is one instruction, and the processor does not have to load the key from another place.

The price is memory: a key can be longer than its value. And you cannot get the value back from the key, because `NOCASE` has lost the case. So the sorter also stores the values.

## Algorithm 3. Groups

There are two common ways to make groups:

- **With a hash table:** keep one entry for each group. This needs one pass and no sort, but all groups must be in memory at the same time.
- **With a sort:** bring the rows of each group together. Then one group is enough in memory, because it is finished as soon as the key changes.

SQLite uses the sort, and so do we. We have a sorter that can use the disk, so the second way works for every size without any more code. If an index already has the right order, there is no sort at all.

This is the program for `SELECT city, count(*) FROM people GROUP BY city`, after a `CREATE INDEX by_city ON people(city)`:

```text
addr  opcode         operands
0     OpenIndex      cursor 0 = index at page 1478
1     Rewind         cursor 0 to the first row, if empty goto 15
2     Column         r8 = cursor 0 column 0
3     JumpIf         if r5 is false or null goto 10
4     JumpIfCompare  if r8 is r7 goto 13
5     AggFinal       r9 = count of a0
6     Copy           r10 = r3
7     Copy           r11 = r9
8     ResultRow      r10 to r11
9     JumpIf         if r6 is true goto 18
10    Copy           r7 = r8
11    Load           r5 = 1
12    Column         r3 = cursor 0 column 0
13    AggStep        a0 += count()
14    Next           cursor 0 to the next row, if found goto 2
15    JumpIf         if r5 is false or null goto 18
16    Load           r6 = 1
17    Goto           goto 5
18    Halt
```

- `r8` is the key of the current row, and `r7` is the key of the open group.
- Address 4: the same key, so only address 13 runs, and the counter grows.
- Address 5 to 8: a new key. The old group is finished, and it becomes a row.
- Address 10 to 12 open the next group.
- Address 15 to 17: after the last row, no new key comes. So the program jumps back to address 5 once more. `r6` says that this is the last time.

Address 4 compares with `IS` and not with `=`. NULL is not equal to NULL, but `GROUP BY` puts all NULLs into one group.

### The functions

An aggregate function has two parts. `AggStep` adds a row to its state, and `AggFinal` makes a value from the state. Between them, the state must stay small. `count` keeps one number, and `avg` keeps a sum and a counter.

Three of them have a surprise:

- **`sum` of integers is an exact integer**, and too large a sum is an error. As soon as there is one real number, the result is a real. `total` is always a real and never fails.
- **`0.1 + 0.2 + ...` loses digits.** Each addition of reals rounds the result. With a million rows, the small errors add up. The algorithm of Kahan, Babuška, and Neumaier keeps the lost part of each addition in a second variable, and adds it at the end:

	```text
	sum    1e16      then add 1.0
	real   1e16      the 1.0 is too small and gets lost
	error  1.0       but we can calculate what is lost: (1e16 - new sum) + 1.0
	```

- **No rows are still one group**, but only without `GROUP BY`. `SELECT count(*) FROM empty` gives one row with 0. With `GROUP BY`, there is no row at all.

### Columns outside of a function

`SELECT city, name, max(age) FROM people GROUP BY city` has no clear meaning: which `name` of the many? Most databases refuse this query. SQLite takes the row that has the largest `age`, and this is very useful. For all other functions, it takes any row of the group. In liteRust and in SQLite, that is the first one.

## Algorithm 4. Nested loops

A join is a loop inside of another loop. For each row of the outer table, the program looks for the rows of the inner table:

```text
for each person p with the name 'person 04242'       index by_name
    for each visit v with v.person = p.id            index by_person
        output p.city, v.place
```

The bytecode is the loop of [lesson 9](09-indexes-and-the-planner.md), twice. `p.id` is a fixed value for the inner loop, as `5` would be. So the inner loop can search in an index with it.

Each condition runs as early as possible. `p.name = ...` needs only `p`, so it is outside of the inner loop. If it fails, the inner loop never starts.

This is only one of three famous algorithms:

| Join | Idea | Good for |
|------|------|----------|
| Nested loop | Search the inner table for each outer row | Few outer rows, and an index |
| Hash join | Put one table into a hash table, and look up each row of the other | Many rows, no index |
| Merge join | Sort both tables by the key, and walk through them together | Rows that are already sorted |

SQLite has only the nested loop. If there is no index, it can build one for a single query, an **automatic index**. This is almost a hash join. liteRust does not do this, so a join without an index is slow.

### `ON` is only a `WHERE`

For an inner join, `a JOIN b ON x WHERE y` means the same as `a, b WHERE x AND y`. So the compiler puts all conditions into one list. This is not true for a `LEFT JOIN`, which has to keep rows without a partner. This is one reason why we leave it out.

## Algorithm 5. The order of the loops

The result of an inner join does not depend on the order of the loops. The time does. The second lab has three tables, and calculates the cost of each order:

```console
python labs/lesson10_joins.py
```

```text
the cost of every order:
  people > visits > places                  76
  people > places > visits               3,183
  places > people > visits               5,322
  visits > people > places           3,725,350
  visits > places > people           3,725,350
  places > visits > people         246,096,705
```

The best order is 3 million times cheaper than the worst one. The rule of thumb is: start with the table that has the fewest rows left after its conditions, and then go where an index helps.

The cost of a plan is easy to calculate from the outside to the inside. If the loops until now give 10 rows, then the next loop runs 10 times:

```text
cost = cost of the outer loops + rows of the outer loops × cost of one search in the new table
rows = rows of the outer loops × matches in the new table
```

### Beam search

Three tables have 6 orders. Ten tables have more than 3 million, and twenty have 2.4 quintillions. We cannot try them all. So the planner builds all plans at the same time, one loop after the other, and forgets the bad ones early:

1. Start with an empty plan.
2. Make each plan longer by each table that is not in it yet, in every possible way.
3. If two plans have the same tables, keep only the cheaper one. The rest of the way is the same for both.
4. Keep the best 12 plans, and go back to 2.

```text
round 1: people (22), places (300)
round 2: people > visits (50), people > places (322)
round 3: people > visits > places (76), people > places > visits (3,183)
```

Rule 3 is **dynamic programming**: a good plan has only good parts. Rule 4 makes it a **beam search**. It can miss the best plan, if that one has a very expensive start. In return, the work grows only slowly: twenty tables need about 2,300 steps. SQLite works in the same way, and it also keeps 12 plans for most joins.

### A wrong guess is expensive here

In a join, the planner multiplies its guesses. A small mistake in the outer loop becomes a large one inside. We remove the index on `visits`, and ask for the visits of one person again:

```text
literust> DROP INDEX by_person;
literust> EXPLAIN QUERY PLAN SELECT p.city, v.place FROM people p JOIN visits v ON v.person = p.id WHERE p.name = 'person 04242';
QUERY PLAN
|--SCAN v
`--SEARCH p USING INTEGER PRIMARY KEY (rowid=?)
literust> ANALYZE;
literust> EXPLAIN QUERY PLAN SELECT p.city, v.place FROM people p JOIN visits v ON v.person = p.id WHERE p.name = 'person 04242';
QUERY PLAN
|--SEARCH p USING INDEX by_name (name=?)
`--SCAN v
```

Without `ANALYZE`, the planner expects 10 people with this name, and so 10 scans of `visits`. This looks more expensive than one scan with a search for each visit. In fact, there is only one such person. After `ANALYZE`, the planner knows this, and the query needs one scan and no search in a loop. SQLite makes the same mistake, and `ANALYZE` repairs it there too.

### A plan can save the sort

Rule 3 has an exception. Look at `ORDER BY a` with an index on `a`. The scan of the index is more expensive than the scan of the table. But its rows are already sorted, and this saves the sort. So a more expensive plan survives if its order is better. At the end, each plan without the right order pays for a sort of its rows: `2 × n × log2(n)`.

`order_left` decides if some loops give the right order. This is easy for one table: compare the terms of `ORDER BY` with the columns of the index. Three more rules make it useful:

- **A column with a fixed value does not count.** With `WHERE city = 'Oslo' ORDER BY city, name`, only the name is important.
- **After the rowid, nothing can be equal.** `ORDER BY id, name` is the same as `ORDER BY id`.
- **In a join, the outer loop comes first.** If it is sorted by a unique key, then the inner loop can give the rest of the order. If two outer rows can be equal, the inner rows of the first one all come before those of the second one, and the order is broken.

## The sorter builds an index

In [lesson 9](09-indexes-and-the-planner.md), `CREATE INDEX` was our weakest point. It searched the place of each entry from the root, and the names came in a mixed order. So it used 187,413 pages. Now it sorts first:

```text
literust> CREATE INDEX by_name ON people(name);
pages: 1482 used, 1226 read from the files
```

With sorted entries, the place of a new one is always the end. So the tree grows from the bottom, and nobody has to search:

```text
                     [ 4 | 8 ··             the root, still open
                    /    |
       [ 1 2 3 ] [ 5 6 7 ] [ 9 10 ··        the last leaf, still open
```

Only one page of each level is open. If an entry does not fit any more, it goes up to the parent, and the next one starts a new page. This has a second advantage: all pages are full. After many inserts in a mixed order, pages are only about 70% full, so the index would be larger and each scan slower.

A `UNIQUE` index needs no search either. Equal keys are neighbours, so one comparison with the last entry is enough.

## What does a name mean?

This part has no famous algorithm, but it took the most care. The same name can mean different things in different places:

- **In `ORDER BY x`, the alias wins.** `SELECT a AS b, b AS c FROM t ORDER BY b` sorts by `a`. But in `ORDER BY b + 0`, the column wins, and this sorts by `b`. In `GROUP BY` and `WHERE`, the column always wins.
- **`ORDER BY 2` is the second result column.** `ORDER BY 1 + 1` is the number 2, which is the same for all rows.
- **With two tables, a name can be ambiguous.** Then SQLite wants `t.a` and not `a`.

`compile::select` solves this before anything else. It replaces every alias, number, and `*` by the real expression. The rest of the compiler never sees them. Each of these rules comes from a test against SQLite, and not from the manual.

## Rust ideas in this step

**A struct of places and not of slices.** A row in the buffer could be a `&[u8]`. But the buffer grows, and then its bytes move, so Rust does not allow this. The sorter stores numbers instead: where a key starts and ends in one large `Vec<u8>`. A new row needs no memory of its own, and a sort moves only the small `Place` values.

**`while let ... && ...`.** The loop `while let Some(runs) = &mut self.runs && runs.count() > MAX_RUNS` has a pattern and a condition in one line. These `let` chains are new in the 2024 edition.

**A temporary file cleans up after itself.** `Disk::create_temporary` creates a file and deletes its name at once. An open file still works without a name, on Windows and on Linux. When Rust drops the last owner, the file is closed, and the operating system frees the space. This also works after an error, and even after a crash. No code has to remember the file.

**`checked_add` says when to change the plan.** The sum of integers is exact as long as `checked_add` returns `Some`. With `None`, the state moves on to reals. The type of the state, an `Option<RealSum>`, shows in which half we are.

**A set of tables in one `u64`.** `TableSet` has one bit for each table. "Are all tables of this condition open?" is one `&` and one comparison. This is also why a join has at most 64 tables, here and in SQLite.

**`total_cmp` for costs.** `f64` has no `Ord`, because of NaN. `f64::total_cmp` gives an order anyway, and works with `sort_by` and `min_by`.

## How this step is tested

**The goal of this step** is that random queries return the same rows in liteRust and in SQLite. Three tests do this with thousands of random queries, and they compare every row in its order. The queries mix joins, conditions, groups, `HAVING`, `ORDER BY` with all its options, `LIMIT`, and `OFFSET`, with and without indexes.

| Test | What it proves |
|------|----------------|
| `random_sorts_and_groups_are_the_same_as_in_sqlite` | One table: every kind of value, collation, and direction |
| `random_joins_are_the_same_as_in_sqlite` | Up to four tables, and an index never changes the rows |
| `random_sums_are_the_same_as_in_sqlite` | `sum`, `avg`, and `total` are equal to the last bit |
| `names_mean_the_same_as_in_sqlite` | Aliases, numbers of columns, and rowids |
| `mistakes_have_the_messages_of_sqlite` | The same message for a wrong query |
| `aggregates_without_rows_still_give_one_row` | The special case of an empty table |
| `an_insert_can_use_any_query` | `INSERT INTO ... SELECT` with groups, joins, and its own table |
| `indexes_change_the_order_but_not_the_rows` | A sort and an index give the same rows |
| `sorts_can_be_larger_than_the_memory` | Sorts that need files, and also more than 16 runs |
| `temporary_files_disappear` | No file stays, also after an error or a query that nobody reads to its end |
| `plans_for_joins_and_orders_have_the_words_of_sqlite` | The same order of loops, and a sort only where SQLite needs one |
| `the_planner_finds_a_good_order_for_the_loops` | A join of 12 tables, where a bad order needs billions of steps |
| `new_indexes_have_a_correct_tree_for_every_size` | The new way to build an index, checked by SQLite, with at most 2% more pages |
| `a_failed_create_index_leaves_nothing` | A `UNIQUE` index for equal values, and errors of the temporary file |
| `a_new_index_is_complete_or_not_there` | The disk fails at every possible moment of the build |
| `an_index_never_brings_an_error` | From lesson 9, now also with values from another table |
| `a_broken_file_stops_a_sort` | A damaged row is an error and not a crash |

**What the comparison found.** `CROSS JOIN` was only another way to write a comma, until the plans of SQLite showed that it fixes the order. A name after `ON` could not be an alias, but SQLite allows this. The first version of the index builder used up to 6% more pages than SQLite. SQLite moves the first entry that does not fit up to the parent. We had taken the last one that fits, so every page had a gap.

**Planted bugs.** I put 69 small mistakes into the code, one at a time. The tests missed six of them at first. The most dangerous one said that a `UNIQUE` index finds at most one row for `x IS NULL`. This is wrong, because NULL is not equal to NULL. The planner would have left out a sort that is needed. The other three made queries only slower: a sort of groups that are already sorted, a sort that costs nothing in the estimate, and a `LIMIT` that does not skip any row. The last two were in the code for the first problem below. My new test for it was useless, because the planner took an order of the loops where nothing can fail. A test of a join has to fix the order with `CROSS JOIN`. Now the tests notice all 69.

**An independent review.** A second reviewer compared about 130,000 random queries and 1,600 random scripts with SQLite. They found no wrong row and no damaged file, but these three problems:

- **An index could turn an answer into an error again.** [Lesson 9](09-indexes-and-the-planner.md) keeps values that can fail out of a search. But it only looked at constants. In a join, the value can be `u.b || 'x'`, and `u.b` can hold a blob that is not a text.
- **The planner was slow for many tables.** Each possible plan copied all its loops, and most plans were thrown away right after that. For 64 tables, a query needed 1.7 seconds. Now a plan copies its loops only if it survives its round, and the same query needs 0.1 seconds.
- **`LIMIT` did not help if its rows are larger than the memory.** The sorter knew no border for them, so almost all rows went to the file. Now it uses the same rule for the file as for the memory: with twice as many rows as needed, merge them and drop half.

## How fast is it?

The [benchmark of step 10](../benchmarks/step-10-sort-group-join.md) has all numbers, with SQLite next to them. The [overview](../benchmarks/README.md#progress) shows how each step changed the speed. The short version, for 50,000 people and 100,000 visits (the last two rows are from the overview):

| Task | liteRust | SQLite |
|---|---|---|
| Sort by name | 59 ms | 33 ms |
| The same, `LIMIT 10` | 28 ms | 12 ms |
| The same, `LIMIT 10`, with an index | 0.25 ms | 0.09 ms |
| Group by city | 53 ms | 31 ms |
| Visits of one person, right order of the loops | 0.28 ms | 0.11 ms |
| Visits of one person, wrong order of the loops | 867 ms | 821 ms |
| `CREATE INDEX` on the name, before this step | 494 ms | 39 ms |
| `CREATE INDEX` on the name, now | 79 ms | 39 ms |

**The plan is more important than the engine.** SQLite is up to three times as fast as liteRust in this table. But a wrong order of the loops makes the same query 3,000 times slower, and it does so in both.

**A sort in front can replace a lot of work.** `CREATE INDEX` now does something extra, the sort. It is still 6 times faster, because each page of the tree is written once and not found again for every name.

**A new feature can cost something, even if you do not use it.** A short search in a transaction needs 5 to 8 µs more than before this step, because the planner has more to think about. The benchmark page shows how SQLite avoids that.

## What is missing

- **`DISTINCT`**, `LEFT JOIN`, `USING`, subqueries, and window functions. They give a clear error.
- **Automatic indexes and hash joins.** A join without an index reads the inner table again for each outer row.
- **Scans that go backwards.** SQLite reads an index from its end for `ORDER BY name DESC`. We sort.
- **Partial sorts.** With an index on `city`, SQLite sorts for `ORDER BY city, name` only the people inside of each city.
- **A fast `count(*)`.** SQLite counts the cells of each page, and does not look at the rows. We do.
- **`min` and `max` from an index.** The smallest entry is the first one, so SQLite reads only one. We read all.
- **Other orders for `GROUP BY`.** `GROUP BY a, b` could use an index on `(b, a)`, because the order of the groups is free. SQLite finds this, and we do not.
- **The rowid as the last column of an index.** For `a = 1 AND rowid = 5`, SQLite searches for both in an index on `a`. We search only for `a`. In a join, this can change the best order of the loops.
- **Better guesses.** Without `ANALYZE`, the planner expects a quarter of the rows for `id > 5`, for every table and every number.

## Compare with Turso

- **[`core/vdbe/sorter.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/vdbe/sorter.rs)** is also an external merge sort, with runs that are called chunks. It keeps only the first 8 bytes of the key in this form, the same idea as our `prefix`. If they are equal, it compares the real values with all rules. So its keys need less memory, and ours need no rules.
- **The merge** uses the `BinaryHeap` of the standard library, and merges all chunks at once. With more chunks, each one gets a smaller part of the memory. Our tournament has a limit of 16, as in SQLite.
- **`compute_best_join_order`** in [`core/translate/optimizer/join.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/translate/optimizer/join.rs) uses dynamic programming without our rule 4, so it always finds the cheapest plan. The work doubles with each table. Above 12 tables, it changes to a greedy search, which only looks for the best next table.
- **`HashBuild`** and its neighbours in `core/vdbe/insn.rs` are a hash join, which SQLite does not have.
- **`sum`** uses the same algorithm against rounding errors, and gives it the short name KBN.

## Exercises

1. An index on `(city, name)` exists. Which of these queries need a sort?

	```sql
	SELECT city, name FROM people ORDER BY city;
	SELECT city, name FROM people ORDER BY name;
	SELECT city, name FROM people WHERE city = 'city 1' ORDER BY name;
	SELECT city, name FROM people ORDER BY city, name DESC;
	```

	<details><summary>Answer</summary>

	The second one and the fourth one. The names are sorted only inside of each city, and the third query has only one city. For the fourth one, the index would need `name DESC`. Try it with `EXPLAIN QUERY PLAN`.

	</details>

2. The sorter has 2 MB of memory, and a merge takes 16 runs. How much data can it sort with one pass of merging? How much with two?

	<details><summary>Answer</summary>

	About 16 × 2 MB = 32 MB with one, and 16 × 32 MB = 512 MB with two. The third pass is enough for 8 GB. The memory stays at 2 MB for the buffer and 16 × 64 KB for the merge.

	</details>

3. In `play` in `src/sorter/merge.rs`, change `right_key < left_key` to `right_key <= left_key`. Which queries give another result, and is it wrong?

	<details><summary>Answer</summary>

	Only sorts that need a file, and only rows with equal keys: the newer run now wins a draw. SQL allows every order for equal rows, so it is not wrong. But the tests against SQLite and `rows_with_the_same_key_keep_their_order` notice it.

	</details>

4. `SELECT * FROM a, b WHERE a.x + 0 = b.y` with an index on `b(y)`, and an index on `a(x)`. Which table must be outside?

	<details><summary>Answer</summary>

	`a`. Then `a.x + 0` is a fixed value for the inner loop, which can search in `b(y)`. The other way around, the search would need `a.x` alone, but the index on `x` is not sorted by `x + 0`.

	</details>

5. Why does `WHERE count(*) > 5` fail, and `HAVING count(*) > 5` does not? And why can `HAVING city = 'city 1'` be slower than the same condition after `WHERE`?

	<details><summary>Answer</summary>

	`WHERE` runs for each row, before there are groups. `HAVING` runs once for each finished group. The condition on `city` is allowed in both places. After `WHERE`, it removes rows before the sort, and it can use an index. After `HAVING`, all rows are sorted and counted first.

	</details>

6. The beam search keeps 12 plans. With only one, it can miss the best order. Change the lab: replace `places` by a table `colors` with 10 rows and no condition, and let the first search in `people` find 10 rows. What does the search find with 1 survivor, and with 2?

	<details><summary>Answer</summary>

	With 1 survivor, the plan is `colors > people > visits` and costs 3,647. A scan of 10 rows is the cheapest start, but then everything else runs 10 times. With 2 survivors, the search finds `people > visits > colors`, which costs 962. Here, the most expensive start gives the best plan.

	</details>

## Read more

- [Query planning in SQLite](https://www.sqlite.org/queryplanner.html#_sorting), with pictures of sorts by index
- [The next-generation query planner](https://www.sqlite.org/queryplanner-ng.html), about the search for the best join
- [SELECT](https://www.sqlite.org/lang_select.html#bareagg), about columns outside of aggregate functions
- [Kahan summation](https://en.wikipedia.org/wiki/Kahan_summation_algorithm)
- `vdbesort.c` in SQLite, whose first comment explains the sorter
- Donald Knuth, *The Art of Computer Programming*, volume 3, about merges with many tapes
