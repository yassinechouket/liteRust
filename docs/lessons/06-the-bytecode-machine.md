# Lesson 6. The bytecode machine

After this lesson, you can read the bytecode of a query, and explain how a compiler emits a jump to a place that does not exist yet.

liteRust now runs `SELECT` queries on real SQLite files.

| File | Job |
|------|-----|
| [`src/compile.rs`](../../src/compile.rs) | Turns the tree of a `SELECT` into a program |
| [`src/compile/builder.rs`](../../src/compile/builder.rs) | Collects instructions, and gives out registers and labels |
| [`src/compile/expression.rs`](../../src/compile/expression.rs) | Code for values and conditions |
| [`src/compile/table.rs`](../../src/compile/table.rs) | Reads the columns of a table from its `CREATE TABLE` text |
| [`src/vdbe.rs`](../../src/vdbe.rs) | The machine: registers, cursors, and one loop |
| [`src/vdbe/insn.rs`](../../src/vdbe/insn.rs) | The list of instructions |
| [`src/vdbe/operator.rs`](../../src/vdbe/operator.rs), [`pattern.rs`](../../src/vdbe/pattern.rs), [`function.rs`](../../src/vdbe/function.rs) | Operators, `LIKE` and `GLOB`, and functions |
| [`src/value/convert.rs`](../../src/value/convert.rs), [`compare.rs`](../../src/value/compare.rs) | Conversions and comparisons of values |
| [`src/shell.rs`](../../src/shell.rs) | The interactive shell |
| [`labs/lesson06_machine.py`](../../labs/lesson06_machine.py) | A tiny compiler and machine that show every step |

## Try it first

Lesson 0 made the file `labs/peek.db`. If you do not have it, run `python labs/lesson00_peek.py`. Then start the shell:

```console
cargo run -- labs/peek.db
```

```text
literust> SELECT name, age FROM users WHERE age > 50 LIMIT 2;
linus|55
grace|85
literust> SELECT NULL = NULL, NULL OR 1, '10' > 9, 7 / 2, 1 / 0;
NULL|1|1|3|NULL
literust> .quit
```

Now ask for the program behind a query. `EXPLAIN` compiles the query and prints the result instead of running it:

```text
literust> EXPLAIN SELECT name FROM users WHERE age > 50;
addr  opcode         operands
0     OpenRead       cursor 0 = table at page 2
1     Rewind         cursor 0 to the first row, if empty goto 8
2     Column         r0 = cursor 0 column 2
3     Load           r1 = 50
4     JumpIfCompare  if r0 <= r1 as numbers or null goto 7
5     Column         r2 = cursor 0 column 1
6     ResultRow      r2
7     Next           cursor 0 to the next row, if found goto 2
8     Halt
```

Compare it with the bytecode of SQLite in [Lesson 0](00-big-picture.md). The loop is the same: `Rewind`, `Column`, a comparison, `Column`, `ResultRow`, `Next`, `Halt`.

## The problem

We have a tree from step 5 and cursors from step 2. Something must connect them.

The simplest way is a function that walks over the tree and calculates it. For a table with a million rows, it walks over the same tree a million times. That works, and small databases do it. But SQL needs loops, jumps, and pauses, and a tree does not show them.

SQLite compiles the tree into a program for a machine that exists only in software. It calls this machine the **virtual database engine (VDBE)**. This has three advantages:

- **The work is a flat list.** The machine is one loop with one `match`. It needs no recursion, so a deep expression costs no stack while the query runs.
- **The machine can pause.** Its whole state is a few registers, a few cursors, and the number of the next instruction.
- **You can read the plan.** `EXPLAIN` shows exactly what will happen.

PostgreSQL uses a tree of operators for its plans. Both designs work well. SQLite's authors [compare them](https://www.sqlite.org/whybytecode.html), and the ability to pause is on their list of advantages.

## The machine

It has three kinds of storage:

| Part | Holds |
|------|-------|
| Registers `r0`, `r1`, ... | One value each |
| Cursors | A place in a table |
| Program counter, called `next` | The address of the next instruction |

Each instruction reads some registers and writes at most one. The loop is short:

```rust
while let Some(insn) = self.program.code.get(self.next) {
	let mut jump = None;
	match insn {
		Insn::Goto { target } => jump = Some(*target),
		Insn::ResultRow { start, count } => {
			self.next += 1;
			return Poll::Ready(Ok(Some(registers[*start..start + count].to_vec())));
		}
		Insn::Halt => break,
	}
	self.next = jump.unwrap_or(self.next + 1);
}
```

(This shows 3 of the 57 instructions. Simple queries without an index need 26 of them, and steps 7, 9, and 10 add the others. The `Poll` comes from [step 11](11-async-io-and-simulation.md). Until then, read `Poll::Ready(x)` as `x`.)

Look at `ResultRow`. It just returns from the function. The next call continues at `self.next`, as if nothing had happened. So a query is a Rust `Iterator`, and `SELECT * FROM huge LIMIT 1` reads one row and not the whole table. In SQLite, the function with this job is `sqlite3_step`.

When the program reads the first column, the cursor finds the place of every value in the row, but only once. Each `Column` then decodes just its own value. [Lesson 9b](09b-make-it-faster.md) shows how much time this saves.

## Algorithm 1. Code generation in one pass

The compiler walks over the tree once. For each node, it emits the code for the children first, and then one instruction that uses their registers. For `age + 1`:

```text
Column   r1 = cursor 0 column 2
Load     r2 = 1
Add      r0 = r1 + r2
```

The recursion is still there, but it runs once for each query, and not once for each row.

### A jump to an unknown place

`Rewind` must jump to the end if the table is empty. But when the compiler emits `Rewind`, the end does not exist yet. The solution is called **backpatching**, and it has three parts:

1. `label` returns a new number that has no address yet. The jump gets this number.
2. `place` gives the label the address of the instruction that comes next.
3. `finish` looks at each jump and replaces the label by its address.

The lab shows it for a condition with three comparisons:

```console
python labs/lesson06_machine.py "a > 1 AND (b = 2 OR NOT c = 3)"
```

```text
WHERE a > 1 AND (b = 2 OR NOT c = 3), with labels:
  0  if a <= 1 or null goto next
  1  if b = 2 goto skip
  2  if c = 3 or null goto next
  3  row
  4  next goto top
  5  halt

places: top = 0, next = 4, skip = 3

with addresses:
  0  if a <= 1 or null goto 4
  1  if b = 2 goto 3
  2  if c = 3 or null goto 4
  3  row
  4  next goto 0
  5  halt

run, first row is (1, 2, 3):
  0  if a <= 1 or null goto 4       true   -> 4
  4  next row is (5, 2, 3)
  0  if a <= 1 or null goto 4       false  -> 1
  1  if b = 2 goto 3                true   -> 3
  3  result: (5, 2, 3)
  4  next row is (5, None, 3)
  0  if a <= 1 or null goto 4       false  -> 1
  1  if b = 2 goto 3                NULL   -> 2
  2  if c = 3 or null goto 4        true   -> 4
  4  next row is (5, 0, 4)
  0  if a <= 1 or null goto 4       false  -> 1
  1  if b = 2 goto 3                false  -> 2
  2  if c = 3 or null goto 4        false  -> 3
  3  result: (5, 0, 4)
```

The program has no `AND`, no `OR`, and no `NOT`. The next section explains where they went.

## Algorithm 2. Conditions become jumps

A condition in `WHERE` does not need a value. It only decides where to go. So the compiler has a second way to compile an expression: `jump_if(condition, truth, or_null, target)`. It means "jump to the target if the condition is equal to `truth`". For `WHERE`, `truth` is false: skip the row if the condition fails.

- **`NOT x`** needs no code. It calls the same function for `x` with the opposite `truth`.
- **A comparison** uses the opposite operator if `truth` is false. `age > 50` becomes `if age <= 50`.
- **`x AND y`, and we wait for false.** One false is enough for `AND`. So both sides can jump to the target.
- **`x AND y`, and we wait for true.** The left side cannot decide this alone. If it is false, it skips the right side. Then the right side decides.
- **`OR`** is the mirror of `AND`, because one true is enough. The function `jump_if_both` handles all four cases.

This also gives **short-circuit evaluation** for free. If the left side of `AND` is false, the right side never runs.

## NULL is a third truth value

In SQL, NULL means "unknown". `NULL = NULL` is not true, because two unknown values can be different. The result is again unknown. So logic in SQL has three values:

| `a` | `b` | `a AND b` | `a OR b` |
|-----|-----|-----------|----------|
| 1 | NULL | NULL | 1 |
| 0 | NULL | 0 | NULL |
| NULL | NULL | NULL | NULL |

You can derive the table with one question: does the answer depend on the unknown value? For `0 AND NULL`, it does not, because the result is false in both cases. In Rust, `Option<bool>` is exactly this type.

`WHERE` keeps a row only if the condition is true. Unknown is not enough. That is the reason for `or null` in the bytecode. The program above tests the opposite, `age <= 50`, and a NULL must also jump.

This is a famous source of mistakes. When you flip a comparison, NULL does not flip with it: `NOT (NULL > 50)` is NULL, and not true. So `NOT` changes `truth` but keeps `or_null`.

The best-known trap is `NOT IN`:

```sql
SELECT 2 NOT IN (1, NULL);
```

The result is NULL. The list means `2 = 1 OR 2 = NULL`, which is unknown, and `NOT` of unknown is unknown. If one NULL gets into the list, a `WHERE x NOT IN (...)` never returns a row.

## Comparing values of different types

A column in SQLite can hold values of any type. So the machine must be able to compare 5 with `'5'`. There are two rules.

**Types have an order.** NULL comes first, then numbers, then texts, then blobs. Each text is larger than each number, so `'1' > 100` is true.

**Affinity comes before that.** Affinity is the type that a column prefers. SQLite finds it by looking for parts of words in the name of the type:

| The name contains | Affinity |
|-------------------|----------|
| `INT` | `INTEGER` |
| `CHAR`, `CLOB`, `TEXT` | `TEXT` |
| `BLOB`, or there is no type | `BLOB`, which means none |
| `REAL`, `FLOA`, `DOUB` | `REAL` |
| Anything else | `NUMERIC` |

The first matching row counts. So `FLOATING POINT` is an integer type, because `POINT` contains `INT`.

If one side of a comparison is a column of numbers, a text on the other side becomes a number first. This gives results that look strange until you know the rule:

| Expression | Result | Reason |
|------------|--------|--------|
| `'10' > 9` | 1 | Two fixed values have no affinity, and a text is larger than a number |
| `'5' < 50` | 0 | The same |
| `CAST('5' AS INT) < '50'` | 1 | The cast has an affinity, so `'50'` becomes 50 |
| `CAST('5' AS INT) < 'abc'` | 1 | `'abc'` is not a number, so it stays a text |

The compiler chooses the affinity, because it knows the columns. The machine only sees `as numbers` or `as texts` in the instruction. The **collation**, for example `NOCASE`, works in the same way.

### Numbers are hard too

- **Overflow is not an error.** `9223372036854775807 + 1` becomes the real number 9.2233720368547758e+18.
- **An integer and a real cannot simply be compared as reals.** An `f64` has 53 bits for its digits. 9007199254740993 would become 9007199254740992.0, and the comparison would say "equal". `compare_integer_with_real` compares the whole parts as integers first.
- **0.1 has no exact binary form.** With 17 digits, it would print as 0.10000000000000001. SQLite first tries fewer digits, and uses them if they give the same number back.

## Algorithm 3. LIKE without exponential time

`%` matches any number of characters. The obvious solution tries all lengths for each `%`. With several of them, the possibilities multiply. For `'aaaa...' LIKE '%a%a%a%b'`, such a program would run for years.

The trick is that only the last `%` ever needs to change. If a later part does not fit, the last `%` takes one more character. The ones before it already found the earliest place, and a later place can never help. So `parts_match` remembers one position to go back to. The time is at most the length of the text times the length of the pattern.

## Where the columns come from

The file does not store a list of columns. It only stores the text of `CREATE TABLE`. So the compiler parses that text with the parser from step 5, for each query. SQLite does the same, but only once, when it needs the schema for the first time.

Three details of real tables:

- **`INTEGER PRIMARY KEY`** is the rowid. The record holds NULL, and the value is the key of the tree. So the compiler emits `Rowid` instead of `Column`. This only works for exactly the word `INTEGER`. An `INT PRIMARY KEY` is a normal column.
- **`ALTER TABLE ... ADD COLUMN`** does not change old rows. Their records are too short, and `Column` returns the default value.
- **A `REAL` column stores 5.0 as the integer 5** to save space. `RealAffinity` turns it back.

## Rust ideas in this step

**An enum for instructions.** In SQLite, each instruction has the same five fields, `P1` to `P5`. `P2` is a jump target for one opcode and a register for another. Here, each variant has its own named fields, and a forgotten one does not compile.

**`Iterator` for a paused machine.** `Rows` implements `Iterator<Item = Result<Vec<Value>>>`. Then `for`, `take`, and `collect` work. `collect` can even turn many results into one `Result<Vec<_>>` that stops at the first error.

**Function pointers in a table.** `function.rs` has a `static` array. Each entry has a name, the allowed number of arguments, and a closure. A closure that captures nothing is a plain `fn` pointer, so it can be in a `static`. An instruction then holds a `&'static Function`, and the machine does not search for the name again.

**Borrowing separate fields.** The loop holds a reference to `self.program` while it changes `self.registers`. The compiler accepts this, because both are fields used in the same function. A method such as `self.set(reg, value)` in the loop would borrow all of `self` and fail.

**`EXPLAIN` needs no special case.** `Program::explain` returns another program, which loads the lines as fixed values and emits them as rows. The shell prints them like any result.

## How this step is tested

**The main test** builds random queries from a list of 86 shapes, up to three levels deep. The table has columns with every affinity and every collation, and difficult values, such as `' 9 '`, `'1e1'`, and the largest integer. Four threads run 2,000 queries each in both engines. The rows and the types must be the same.

| Test | What it proves |
|------|----------------|
| `random_queries_give_the_same_rows_as_sqlite` | The main test |
| `null_means_unknown` | All pairs of 1, 0, and NULL, as a value and as both kinds of jump |
| `texts_are_compared_with_the_same_collation_as_in_sqlite` | Each pair of 15 texts, compared in 7 ways |
| `limit_and_offset_choose_the_same_rows_as_in_sqlite` | 21 values for `LIMIT` and `OFFSET`, including `'2'`, 1.5, and NULL |
| `table_definitions_mean_the_same_as_in_sqlite` | 16 ways to define a table |
| `old_rows_get_the_default_of_a_new_column` | 15 kinds of `DEFAULT` |
| `numbers_become_the_same_texts_as_in_sqlite` | 20,000 numbers, including the smallest possible ones |
| `patterns_match_like_in_sqlite` | 6,000 pairs of a text and a pattern |
| `explain_shows_the_program` | The exact program for one query |
| `the_shell_sees_the_changes_of_other_programs` | The shell never shows old data |
| `the_deepest_queries_fit_on_the_stack_of_the_program` | 12 kinds of queries close to the limit of 100 levels, in the real program |

These tests found real mistakes. In 120,000 queries, only two functions were wrong: `substr` with a start far before the text, and `replace` with an empty pattern and a NULL. The numbers were harder. My first version rounded twice, to 18 and then to 17 digits, and 1 of 230 numbers ended in another digit. I read SQLite's code and found that it also rounds twice, but the first time to 18 or 19 digits.

**Planted bugs.** I put 152 small mistakes into the code, one at a time, and ran the tests for each. At first, the tests missed 14 real ones. Most of them were about collations: random queries rarely put `COLLATE` in the right place and also compare two texts that differ only in case. A random test is only as good as the values it picks. So there is now a separate test that compares each pair of 15 texts in 7 ways.

Now the tests notice 150 of the 152. One of the other two changes nothing that a query can see. The last one removes the size limit for `||`, and a test for it would need a text of 1 GB.

**An independent review.** A second reviewer, who did not write the code, compared about 2,800 more queries with SQLite. It found mistakes that my tests could not find, because I had not thought of the cases:

- **The shell showed old data.** The pager keeps pages in memory, and nothing told it that another program had changed the file. Now the shell opens the file again for each statement, which costs about 0.2 milliseconds.
- **A type in quotes hid the rowid.** For `a "INTEGER" PRIMARY KEY`, each `a` was NULL.
- **`ESCAPE` was not checked if the text was NULL.** SQLite checks it first, and returns an error.
- **A comment before `.tables`** gave a syntax error in the shell.
- **Long input was slow.** The shell started its search for a semicolon at the beginning again for each line. 100,000 statements on one line did not finish in 12 seconds.

## What is missing

- **Later steps:** changes come in step 7, indexes in step 9, and `ORDER BY`, `DISTINCT`, `GROUP BY`, aggregates, and joins in step 10. liteRust says "not supported" for all of them. So `SELECT count(*)` does not work yet.
- **Each query reads the whole table.** Even `WHERE id = 42` does, although the tree could find this row at once. Step 9 adds this.
- **A fixed value is loaded again for each row.** SQLite moves such instructions out of the loop. Exercise 5 is about this.
- **An alias of a result column** does not work in `WHERE`. SQLite allows it, standard SQL does not.
- **The name of a result column** such as `1+2` is the printed tree `(1 + 2)`. SQLite uses the text of the query.
- **Extreme numbers** can differ in the 17th digit. For very large or small exponents, SQLite calculates with rounded powers of ten. Both texts give back the same number.
- **Changes during a query.** If another program changes the file while a query runs, the query can return old and new rows together. Step 8 solves this with snapshots.
- **Rare names and defaults.** For rows from before an `ADD COLUMN`, a few unusual defaults differ, such as `TEXT DEFAULT 12345678901234567890`. In a query on `sqlite_schema`, `sqlite_master.name` does not work. An unknown collation is an error in some places where SQLite ignores it.
- **Only 19 functions exist.** The list is in `function.rs`, and `coalesce`, `ifnull`, and `iif` are in the compiler. For all others, the message is "no such function".

## Compare with Turso

The compiler is in [`core/translate`](https://github.com/tursodatabase/turso/tree/8f48234efdc304a38ef53735082b6666cbe9221c/core/translate), and the machine is in [`core/vdbe`](https://github.com/tursodatabase/turso/tree/8f48234efdc304a38ef53735082b6666cbe9221c/core/vdbe):

- **`Insn`** in `insn.rs` is an enum with named fields, like ours. It has more than 200 variants.
- **`allocate_label`** and **`preassign_label_to_next_insn`** in `builder.rs` are our `label` and `place`.
- **`translate_expr`** is our `value_into`, and **`translate_condition_expr`** is our `jump_if`. Its `ConditionMetadata` has three targets, for true, false, and NULL. We have one target and a flag.
- **`emit_constant_insns`** moves fixed values out of the loop.
- **`normal_step`** in `mod.rs` is the loop. It calls one function for each instruction, such as `op_result_row`, and not one large `match`. Each function can also answer "wait for I/O", which is the topic of step 11.

## Exercises

1. Write down the program for `SELECT name FROM users LIMIT 3`. Then check it with `EXPLAIN`.

	<details><summary>Answer</summary>

	`Load` 3 and `MustBeInt` come first. `JumpIf` goes to the end if the limit is 0. Then `OpenRead` and `Rewind`, and in the loop `Column`, `ResultRow`, `CountRow`, and `Next`. `CountRow` comes after `ResultRow`, so the machine stops without looking for a fourth row.

	</details>

2. Imagine that some rows of `users` have no age, so `age` is NULL there. Do these two queries together return all rows? `SELECT * FROM users WHERE age > 50` and `SELECT * FROM users WHERE NOT age > 50`

	<details><summary>Answer</summary>

	No. For a NULL, both conditions are NULL, so neither query returns the row. You need a third query with `age IS NULL`.

	</details>

3. Predict the jumps for `WHERE NOT (a = 1 OR b = 2)`. Which operators appear? Check it with the lab.

	<details><summary>Answer</summary>

	`if a = 1 or null goto next` and `if b = 2 or null goto next`. We wait for false, and `NOT` turns this into true. One true is enough for `OR`, so both sides jump to the same target. This is De Morgan's law, and nobody wrote it down in the code.

	</details>

4. Why does `LIMIT -1` return all rows, although `CountRow` has no special case for it?

	<details><summary>Answer</summary>

	`CountRow` subtracts 1 and stops at exactly 0. From -1 it goes to -2, -3, and so on, and it never gets to 0.

	</details>

5. In the first program of this lesson, `Load r1 = 50` runs for each row. How would you move it out of the loop, although the compiler emits code in one pass?

	<details><summary>Answer</summary>

	The builder can keep a second list for such instructions. At the end, it puts this list behind the program and adds a jump to it at the start and a jump back at its end. That is why SQLite's programs start with `Init` and end with `Goto`. Be careful with a value that a skipped branch would never calculate: `iif(1, 5, abs(-9223372036854775807 - 1))` must not report the overflow.

	</details>

6. Add the function `sign(x)`. It returns -1, 0, or 1, and NULL if `x` is not a number. Which files must change?

	<details><summary>Answer</summary>

	Only `function.rs`: one entry in `FUNCTIONS`, and the length of the array. The compiler finds the name in the table and checks the number of arguments. The machine calls the function pointer. Compare your function with SQLite for `sign('5')` and `sign('5x')`.

	</details>

## Read more

- [The SQLite bytecode engine](https://www.sqlite.org/opcode.html), with the list of all opcodes
- [Why SQLite uses bytecode](https://www.sqlite.org/whybytecode.html), a comparison with trees of operators
- [Datatypes in SQLite](https://www.sqlite.org/datatype3.html), with the rules for affinity and comparisons
- [Handling of NULL in SQLite and other databases](https://www.sqlite.org/nulls.html)
- [Crafting Interpreters, chapter 23](https://craftinginterpreters.com/jumping-back-and-forth.html), backpatching in another language
