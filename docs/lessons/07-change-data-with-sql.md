# Lesson 7. Change data with SQL

After this lesson, you can explain why an `UPDATE` first makes a list of rows, and in which order a database checks the rules of a table.

liteRust now runs `CREATE TABLE`, `INSERT`, `UPDATE`, and `DELETE` on real SQLite files.

| File | Job |
|------|-----|
| [`src/compile/change.rs`](../../src/compile/change.rs) | Code for `INSERT`, `UPDATE`, and `DELETE`, and for the rules of a table |
| [`src/compile/create.rs`](../../src/compile/create.rs) | Code for `CREATE TABLE` |
| [`src/compile/table.rs`](../../src/compile/table.rs) | Now also knows defaults, `NOT NULL`, `CHECK`, and `STRICT` |
| [`src/vdbe.rs`](../../src/vdbe.rs) | New instructions, lists in memory, and the choice between commit and rollback |
| [`src/value/convert.rs`](../../src/value/convert.rs), [`strict.rs`](../../src/value/strict.rs) | Types of stored values |
| [`src/database.rs`](../../src/database.rs) | `execute` for changes, next to `query` for reads |
| [`tests/integration/change.rs`](../../tests/integration/change.rs) | Runs each statement in both engines |
| [`labs/lesson07_halloween.py`](../../labs/lesson07_halloween.py) | Shows an `UPDATE` that meets its own changes |
| [`labs/lesson07_crash.py`](../../labs/lesson07_crash.py) | Shows what a crash does without a log |

## Try it first

Make a new database, and start the shell:

```console
cargo run -- create labs/pets.db
cargo run -- labs/pets.db
```

```text
literust> CREATE TABLE pets(id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INT CHECK (age >= 0));
literust> INSERT INTO pets(name, age) VALUES ('Rex', 3), ('Tom', '5'), ('Bo', 2.0);
literust> UPDATE pets SET id = id + 10, age = age + 1 WHERE age > 2;
literust> SELECT * FROM pets;
3|Bo|2
11|Rex|4
12|Tom|6
literust> INSERT INTO pets VALUES (11, 'Kim', 1);
error: UNIQUE constraint failed: pets.id
literust> INSERT INTO pets VALUES (12, 'Kim', -1);
error: CHECK constraint failed: (age >= 0)
```

The text `'5'` became the integer 5, and 2.0 became 2. The last statement breaks two rules, and the error names only one of them. Both are topics of this lesson.

The file is a normal SQLite database. Open it with real SQLite:

```console
python -c "import sqlite3; print(sqlite3.connect('labs/pets.db').execute('SELECT * FROM pets').fetchall())"
```

```text
[(3, 'Bo', 2), (11, 'Rex', 4), (12, 'Tom', 6)]
```

## The problem

Step 4 can insert a record into a tree, and step 6 can run a program. So what is missing? Four questions:

1. Which rowid does a new row get?
2. What happens if a statement changes the same table that it reads?
3. When does the database convert the values, and when does it check the rules?
4. What happens to the first 5 rows if the sixth row is wrong?

## Algorithm 1. Choose a rowid

`NewRowid` goes to the last row of the tree and adds 1. This takes one path from the root to a leaf, so it is as fast as any other search. An empty table starts at 1.

Three consequences:

- **SQLite can use a rowid again.** If you delete the last row, the next row gets the same number. `AUTOINCREMENT` prevents this, with an extra table that remembers the largest number. We do not support it.
- **Gaps stay.** Nobody looks for free numbers in the middle.
- **The largest number is a dead end.** If a row has the rowid 9223372036854775807, there is no next one. SQLite then tries up to 100 random numbers, and we do too. After that, the error is "database or disk is full".

New rows always go to the right end of the tree. That is the reason for the fast path `balance_quick` in SQLite.

## Algorithm 2. Two passes

In 1976, researchers at IBM gave a raise of 10% to all employees with a salary below 25,000 dollars. After the statement, everybody earned at least 25,000. They found the reason on Halloween, and it has been the **Halloween problem** since then.

The scan went through an index in the order of the salary. Each raise moved the employee forward in this order, and the scan met the same person again. It continued until the salary was too high for the condition.

In liteRust, a table is ordered by its rowid. So the same thing happens when a statement changes the rowid. The lab runs the statement both ways:

```console
python labs/lesson07_halloween.py 10
```

```text
UPDATE OR REPLACE t SET id = id + 10, table: {1: 'ada', 2: 'linus', 3: 'grace'}
one pass:
  ada: 1 -> 11
  linus: 2 -> 12
  grace: 3 -> 13
  ada: 11 -> 21
  linus: 12 -> 22
  grace: 13 -> 23
  ada: 21 -> 31
  linus: 22 -> 32
  ... and so on, without an end
two passes:
  list: [1, 2, 3]
  ada: 1 -> 11
  linus: 2 -> 12
  grace: 3 -> 13
  result: {11: 'ada', 12: 'linus', 13: 'grace'}
```

The solution is to read first and to change later. The first pass collects the rowids of the right rows in a list. The second pass goes through the list. You can see both loops in the program:

```text
literust> EXPLAIN DELETE FROM pets WHERE age > 3;
addr  opcode         operands
0     OpenWrite      cursor 0 = table at page 2
1     OpenList       cursor 1 = empty list
2     Rewind         cursor 0 to the first row, if empty goto 9
3     Column         r4 = cursor 0 column 2
4     Load           r5 = 3
5     JumpIfCompare  if r4 <= r5 as numbers or null goto 8
6     Rowid          r0 = cursor 0 rowid
7     Append         cursor 1 += r0
8     Next           cursor 0 to the next row, if found goto 3
9     SortRowids     cursor 1
10    Rewind         cursor 1 to the first row, if empty goto 14
11    Column         r0 = cursor 1 column 0
12    Delete         cursor 0 rowid r0
13    Next           cursor 1 to the next row, if found goto 11
14    Halt
```

(`SortRowids` came with [step 9](09-indexes-and-the-planner.md). It matters only if the first pass uses an index.)

The list has a second advantage. A change can split and merge pages, so a cursor would have to find its place again after each change. Here, no scan is open while the tree changes.

`INSERT INTO t SELECT ... FROM t` has the same problem: the new rows go to the end, where the scan would find them. So the rows of the query also go into a list first. This list holds complete rows, and not only rowids.

A list costs memory. SQLite avoids it when it can prove that it is not needed, for example when no column of the used index changes, or when the query reads a different table. We always use it. It is slower, but it is never wrong.

## Algorithm 3. Check the rules in the right order

The code for one new row does this, in this order:

| Step | Instructions | Why here |
|------|--------------|----------|
| 1. Fill in the defaults | `Load`, or the code of the expression | All later steps need all values |
| 2. Choose the rowid | `NewRowid`, `MustBeInt` | The conditions can use it |
| 3. `NOT NULL` | `JumpIfNotNull`, `Fail` | This is cheap, and a condition can rely on it |
| 4. Convert the values | `ApplyAffinity`, `CheckType` | A condition must see what the table will hold |
| 5. `CHECK` | The code of the condition, `Fail` | |
| 6. Is the rowid free? | `SeekRowid`, `Fail` | This is the only step that reads the table |
| 7. Store the row | `Insert` | |

This explains the error for Kim: `CHECK` comes before the search for the rowid.

Without a `CHECK`, SQLite moves step 4 behind step 6. You can see this only if a `STRICT` table has a row with two mistakes. We do the same, and the random tests noticed when we did not.

One rule surprises many people: **a `CHECK` that is NULL passes.** `CHECK (age >= 0)` accepts a NULL. A `WHERE` keeps a row only if the condition is true, but a `CHECK` rejects a row only if the condition is false. In the code, the difference is one argument of `jump_if`, the function from step 6.

### What to do with a bad row

`INSERT OR ...` and `UPDATE OR ...` choose what happens when a row breaks a rule:

| Words | The bad row | The rows before it |
|-------|-------------|--------------------|
| `OR ABORT`, the default | Error | Undone |
| `OR FAIL` | Error | Stay |
| `OR IGNORE` | Skipped, and the statement goes on | Stay |
| `OR REPLACE` | Replaces the old row with the same rowid | Stay |
| `OR ROLLBACK` | Error | Undone, with the whole transaction |

The compiler handles all of them. For `OR IGNORE`, it emits a jump to the next row instead of `Fail`. For `OR REPLACE`, it leaves out the search in step 6, because `Insert` replaces a row anyway. The machine only needs to know one thing at the end: keep the changes, or undo them.

There are exceptions. A `NOT NULL` column has no old row to replace, so `OR REPLACE` uses the default value. A wrong type in a `STRICT` table always undoes the statement, and so does an overflow in an expression.

## Types on the way into the file

A column has an **affinity**, the type that it prefers. Lesson 6 used it for comparisons. Now it also converts new values, but only if nothing gets lost:

| Value | Column `INT` | Column `REAL` | Column `TEXT` | Column without a type |
|-------|--------------|---------------|---------------|-----------------------|
| `'5'` | 5 | 5.0 | `'5'` | `'5'` |
| `5.0` | 5 | 5.0 | `'5.0'` | 5.0 |
| `5.5` | 5.5 | 5.5 | `'5.5'` | 5.5 |
| `'5x'` | `'5x'` | `'5x'` | `'5x'` | `'5x'` |
| `x'35'` | `x'35'` | `x'35'` | `x'35'` | `x'35'` |

So an `INT` column can hold the text `'5x'`. Most other databases return an error. SQLite calls its way flexible typing, and since 2021 it also has `STRICT` tables, which return an error like the others.

Two details that you can only see in the file:

- **A `REAL` column stores 5.0 as the integer 5.** The integer needs 1 byte, and the real number needs 8. `ShrinkReal` does this just before `Insert`, and `RealAffinity` turns it back when a query reads it.
- **`-0.0` stays a real number**, because no integer can hold its sign.

## CREATE TABLE is an INSERT

A new table needs two things: an empty tree, and a row in `sqlite_schema` that says where the tree starts.

```text
literust> EXPLAIN CREATE TABLE toys(name);
addr  opcode         operands
0     OpenWrite      cursor 0 = table at page 1
1     Load           r0 = 'table'
2     Load           r1 = 'toys'
3     Load           r2 = 'toys'
4     CreateTree     cursor 1 = new tree, r3 = its page
5     Load           r4 = 'CREATE TABLE toys(name)'
6     NewRowid       r5 = new rowid for cursor 0
7     Insert         cursor 0 rowid r5 = r0 to r4
8     ChangeSchema
9     Halt
```

The row holds the text of the statement. It is the only place that knows the columns, so the text must be exactly right. We keep it as it was written, with its comments and spaces, and only the start is always `CREATE TABLE`. This is why the syntax tree now has a `text` field for this one statement.

`ChangeSchema` adds 1 to the **schema cookie**, a number in the header of the file. Another program that has the file open keeps the list of tables in memory. It compares the cookie before each statement, and reads the list again if the number is different.

## All or nothing, but only for errors

A statement changes pages in the cache of the pager, and not in the file. So undoing a statement is easy: the pager forgets the changed pages. The function that decides is short:

```rust
if result.is_err() {
	match machine.undo {
		Undo::Nothing => {}
		Undo::Statement => pager.undo(),
		Undo::Transaction => pager.rollback(),
	}
}
```

This is safe against a wrong row. **It is not safe against a crash.** The commit of this step writes one page after the other into the database. If the power fails in between, the file has some new pages and some old ones.

The second lab shows it. It runs a real `UPDATE` with liteRust, and then builds the file as this commit would leave it after each write:

```console
python labs/lesson07_crash.py
```

```text
UPDATE fruits SET name = name || ', very ripe' WHERE rowid < 15
without a log, the commit writes the pages [1, 2, 3, 4]
stopped before the first write: 40 rows, check: ok
stopped after page 1: 40 rows, check: ok
stopped after page 2: 40 rows, check: Tree 2 page 3 cell 23: Rowid 24 out of order
stopped after page 3: 32 rows, check: ok
stopped after page 4: 40 rows, check: ok
```

Look at the line for page 3. Eight rows are gone, and the check of SQLite says "ok". The longer names did not fit on page 3, so some rows moved to page 4. The old copy is already overwritten, and the new copy is not written yet. No program can find out later that something is missing.

An error of the disk has the same effect as a crash: some pages are new, and some are old. In this step, liteRust then refuses to use the open database any further, because it no longer knows what is in the file.

No clever order of the writes solves this in general. The database must write somewhere else first. That is the write-ahead log, and [lesson 8](08-transactions-and-recovery.md) builds it.

## Rust ideas in this step

**The type system separates reading from writing.** `query(&self)` borrows the database for as long as the rows exist. `execute(&mut self)` needs it alone. So this does not compile, and no test is needed for it:

```rust,ignore
for row in db.query("SELECT name FROM pets")? {
	db.execute("DELETE FROM pets")?; // error: cannot borrow `db` as mutable
}
```

SQLite allows this program, and its manual says that the result is undefined. Within one statement, the compiler of Rust cannot help, because the loop is data and not Rust code. That is where the two passes are needed.

**Borrow late.** In step 6, each cursor held a reference to the pager. A cursor that only reads would then block all writes. Now a cursor is only a place: a root page, a path, and a rowid. The pager comes as an argument with each call:

```rust,ignore
enum Access<'a> {
	Read(&'a Pager),
	Write(&'a mut Pager),
}
```

The machine is the same for both. `Rows` lends it a `Read`, and `execute` lends it a `Write`. In [lesson 12](12-concurrent-writers.md), `Write` gets the name `Pages`, and there is a third kind for changes that stay in memory.

**An enum for two kinds of cursors.** `Rewind`, `Next`, and `Column` work on tables and on lists. So `INSERT ... SELECT` needs no special loop.

**An enum instead of two flags.** The rowid of a new row is `Free`, `Unknown`, or `MovedFrom(register)`. With two flags such as `is_update` and `has_new_rowid`, one of the four combinations would make no sense.

**A closure for the part that differs.** `for_each(cursor, |compiler, next| ...)` emits a loop, and its caller emits the body. `select` takes a function for the last instruction of each row, which is `ResultRow` for a query and `Append` for an `INSERT`.

## How this step is tested

**The main test** builds random statements for five definitions of a table, with 1,200 statements each. After each statement, it compares the number of changed rows or the message of the error, and then all rows. At the end, it compares the stored values, which also shows 5 and 5.0 as different, and SQLite checks the structure of our file.

| Test | What it proves |
|------|----------------|
| `one_script_gives_the_same_data_in_both_engines` | The goal of this step |
| `random_scripts_give_the_same_rows_as_sqlite` | The main test, with 6,000 statements |
| `mistakes_have_the_same_messages_as_in_sqlite` | 28 wrong statements |
| `definitions_have_the_same_mistakes_as_in_sqlite` | 17 wrong definitions, and unusual ones that are right |
| `special_values_and_columns_work_like_in_sqlite` | Limits of integers, `-0.0`, and a column with the name `rowid` |
| `a_new_rowid_follows_the_largest_one` | Negative, deleted, and largest rowids |
| `a_statement_does_not_see_its_own_changes` | Six statements that need two passes |
| `an_error_undoes_only_its_own_statement` | `OR FAIL`, and errors in the middle of a script |
| `unused_rules_and_values_do_not_matter` | What SQLite does not check and does not calculate |
| `an_open_connection_sees_our_changes` | The schema cookie |

**What the comparison found.** I had read the rules in the manual and in the code of SQLite, and the first run still found four mistakes. The strangest one: SQLite stores the real number -9223372036854775808.0 as an integer, but it does not do this for the same number as a text.

**Planted bugs.** I put 94 small mistakes into the code, one at a time. At first, the tests missed nine real ones, such as a table with the same name as a trigger. A new test for one of them even found another wrong message. Now they notice all except three, and these change nothing that a user can see. One of them taught me something. I removed the jump for a missing row in the second pass, and nothing failed. I had believed that `OR REPLACE` needs it. Exercise 2 is the result.

**An independent review.** A second reviewer compared about 30,000 more random statements, and then looked for cases that my generator could not make:

- **A failed commit could lead to damage later.** Imagine that the disk reports an error at the very end of a commit. All pages are in the file, but our pager went back to the old number of pages. The next statement used a page that already belonged to the table. The database then refused to work after a failed commit, until you opened it again. Step 8 has a better answer.
- **`-0.0` was not accepted as a rowid.** SQLite turns it into 0, but only here. The text `'-0.0'` is an error in both engines.
- **`INTEGER GENERATED ALWAYS PRIMARY KEY`** without an expression is just `INTEGER PRIMARY KEY` for SQLite. We stored the row under the wrong rowid.
- **`"TEXT" INT` is a text column.** If the first word of a type has quotes, SQLite ignores the rest.
- **`UPDATE` checked too much.** SQLite looks only at the rules whose columns change. An old row that breaks another rule can still be updated.

None of these is likely in practice. But a wrong rowid is silent, and a database must be right in the unlikely cases too.

## What is missing

- **Safety against a crash**, locks, and `BEGIN`, `COMMIT`, and `ROLLBACK`. Step 8 adds them. Without them, each statement is its own transaction, `OR ROLLBACK` is the same as `OR ABORT`, and two programs can damage the file if they change it at the same time.
- **Tables with an index or a trigger cannot change.** An index must change together with its table, and step 9 does this. `UNIQUE` and a `PRIMARY KEY` that is not an `INTEGER` need an index too.
- **`DROP TABLE`, `AUTOINCREMENT`, and `WITHOUT ROWID`** are not supported.
- **Old files.** A record can store 0 and 1 without any byte, but old versions of SQLite could not read this. Their files have a schema format below 4, and we refuse to change them.
- **Foreign keys.** We refuse a table that has one. But SQLite can have a child table for a table that we change, and we do not look for it. SQLite itself checks foreign keys only after `PRAGMA foreign_keys = ON`.
- **Extreme real numbers in a `TEXT` column.** Lesson 6 explains that the 17th digit can differ. Now this digit can also get into a file. In the review, it happened for 12 of 22,500 random numbers.
- **The message of a `CHECK`** shows the printed tree. SQLite shows the text of the statement, or the name after `CONSTRAINT`.
- **Memory.** The list of the first pass must fit into memory, and so must all changed pages of one statement. SQLite moves both to a temporary file when they grow.

## Compare with Turso

- **[`core/translate/insert.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/translate/insert.rs)** compiles an `INSERT`. `emit_check_constraints` in `core/translate/emitter/mod.rs` has the code for `CHECK`.
- **[`core/translate/emitter/update.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/translate/emitter/update.rs)** compiles an `UPDATE`. A comment there says "general Halloween protection". The list is an ephemeral table, which is a table in memory.
- **[`core/translate/delete.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/translate/delete.rs)** uses a list only if it must. It collects the reasons as values of `DmlSafetyReason`. The list is a `RowSet`, as in SQLite.
- **`op_new_rowid`** in `core/vdbe/execute.rs` has the same 100 attempts. It is a state machine, because each read of a page can wait for the disk.

## Exercises

1. The table `t(id INTEGER PRIMARY KEY)` has the rows 1, 2, and 3. What does `UPDATE t SET id = id + 1` do? And `UPDATE t SET id = id - 1`? Think first, and then try both.

	<details><summary>Answer</summary>

	The first one fails with "UNIQUE constraint failed: t.id". The list is 1, 2, 3, so row 1 wants to become 2 while the old row 2 is still there. The second one works, because row 1 becomes 0, and then 1 is free for row 2. Standard SQL checks the rule only at the end of the statement, so both would work there. SQLite checks it for each row.

	</details>

2. `UPDATE OR REPLACE` can replace a row that is still in the list. Is the row then missing when the second pass gets to it?

	<details><summary>Answer</summary>

	No, but it is a different row. Run `python labs/lesson07_halloween.py 2`: ada moves from 1 to 3 and replaces grace. When the second pass gets to 3, it finds ada there and moves this row again. SQLite gives the same result, and the tests compare it. The code still has a jump for a missing row. With a unique index on another column, `OR REPLACE` can delete a row and leave its rowid empty. Indexes come in step 9.

	</details>

3. Is `UPDATE t SET a = b, b = a` a correct way to exchange two columns?

	<details><summary>Answer</summary>

	Yes. All expressions read the old row through the cursor, and all results go into registers. The row changes only after that. In a language with assignments, such as Rust, you would need a third variable.

	</details>

4. `INSERT INTO pets VALUES (1, 'A', 1), (2, NULL, 2), (3, 'C', 3)` has one bad row. How many rows does the table get with `OR ABORT`, `OR FAIL`, and `OR IGNORE`?

	<details><summary>Answer</summary>

	0, 1, and 2. `OR ABORT` undoes the first row. `OR FAIL` keeps it and stops at the second one. `OR IGNORE` skips the second one and goes on.

	</details>

5. Run the second lab with an `INSERT`: `python labs/lesson07_crash.py "INSERT INTO fruits SELECT name FROM fruits WHERE rowid <= 20"`. What is different from the `UPDATE`, and which result is worse?

	<details><summary>Answer</summary>

	After page 2, SQLite can no longer read the table: "database disk image is malformed". Page 2 is the root, and it already points to a page that has no content yet. This looks worse, but you notice it at once and can use a backup. The lost rows of the `UPDATE` are worse, because nobody notices them.

	</details>

6. The first pass could be left out for `DELETE FROM t WHERE age > 3`, because a deleted row never comes back. What would you have to change in liteRust?

	<details><summary>Answer</summary>

	The cursor of the scan must survive the change. `Delete` can merge pages, so the path in the cursor is no longer right. The machine would remember the rowid, and search for the next larger one after each `Delete`. SQLite has this as an option of its `Delete` instruction, with the name `OPFLAG_SAVEPOSITION`.

	</details>

## Read more

- [The Halloween problem](https://en.wikipedia.org/wiki/Halloween_Problem), with the story of its name
- [INSERT](https://www.sqlite.org/lang_insert.html) and [the ON CONFLICT clause](https://www.sqlite.org/lang_conflict.html) in the SQLite manual
- [STRICT tables](https://www.sqlite.org/stricttables.html) and [the advantages of flexible typing](https://www.sqlite.org/flextypegood.html)
- [How SQLite chooses a rowid](https://www.sqlite.org/autoinc.html)
- [Atomic commit in SQLite](https://www.sqlite.org/atomiccommit.html), which prepares you for step 8
