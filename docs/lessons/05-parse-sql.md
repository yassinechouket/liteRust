# Lesson 5. Parse SQL

After this lesson, you can explain how a program turns text into a tree, and write a parser for expressions with any operators you like.

liteRust can now read SQL. It does not run it yet, but it shows how it understood it.

| File | Job |
|------|-----|
| [`src/sql/lexer.rs`](../../src/sql/lexer.rs) | Splits the text into tokens |
| [`src/sql/ast.rs`](../../src/sql/ast.rs) | The types of the syntax tree |
| [`src/sql/parser.rs`](../../src/sql/parser.rs) | Reads statements, with recursive descent |
| [`src/sql/expression.rs`](../../src/sql/expression.rs) | Reads expressions, with Pratt parsing |
| [`src/sql/print.rs`](../../src/sql/print.rs) | Writes a tree as SQL again |
| [`labs/lesson05_pratt.py`](../../labs/lesson05_pratt.py) | Shows each decision of a small Pratt parser |

## Try it first

The new command prints SQL with parentheses around every operator:

```console
cargo run -- parse "SELECT name FROM users WHERE NOT age = 1 + 2 * 3 OR name LIKE 'a%'"
```

```text
SELECT name FROM users WHERE ((NOT (age = (1 + (2 * 3)))) OR (name LIKE 'a%'));
```

The parentheses are the whole result of this step. The text says nothing about them, but the database must know them.

A mistake shows its place:

```console
cargo run -- parse "SELECT name FROM users WHERE"
```

```text
error: syntax error: expected a value, but the text ends
  SELECT name FROM users WHERE
                              ^
```

## The problem

SQL is a line of characters. The next steps need to know what belongs together, and a line cannot show that. A tree can. The usual name is **abstract syntax tree (AST)**:

```text
   1 + 2 * 3              +
                         / \
                        1   *
                           / \
                          2   3
```

In the tree, the question "what comes first?" is gone. A node needs its children first, so the multiplication runs before the addition.

The way to the tree has two parts:

```text
"1 + 2 * 3"   --lexer-->   1  +  2  *  3   --parser-->   tree
```

## Algorithm 1. The lexer

The lexer, or tokenizer, looks at the first character and decides what kind of **token** starts there. A quote starts a text, a digit starts a number, and a letter starts a word. Then it takes as many characters as possible. This rule is called **maximal munch**. It makes `<=` one token, and not `<` and `=`. In liteRust, the list of symbols has the longer ones first, and the first match wins.

White space and comments end here. The parser never sees them.

SQL has some surprises in this part:

- **`'abc'` is a text, and `"abc"` is a name.** If there is no column with this name, SQLite reads `"abc"` as a text. Its authors call this a mistake that they cannot remove, because old programs depend on it.
- **A quote inside a text is written twice**, as in `'it''s'`. A backslash is a normal character.
- **`12abc` is an error**, and not the number 12 with the alias `abc`.
- **9223372036854775808 is a real number**, because it is larger than the largest `i64`. But -9223372036854775808 is an integer. The minus is a token of its own, so the lexer cannot decide this alone. It returns a `u64`, and the parser looks for a minus before it.

### A keyword is not always a keyword

SQL has 147 keywords in SQLite, and people want to use many of them as names. `SELECT key, action FROM plan` contains three keywords and is valid. SQLite calls this **fallback**: if a keyword does not fit into the grammar, many of them turn into a name.

Our lexer does not know any keywords. It returns a `Word`, and the parser asks for the keyword that it needs. Only the 58 words in `RESERVED` can never be a name without quotes. For example, `FROM` must be one of them. Otherwise `SELECT a FROM t` could give the column `a` the alias `FROM`.

## Algorithm 2. Recursive descent for statements

A grammar consists of rules, such as:

```text
delete  =  DELETE FROM name [ WHERE expression ]
```

**Recursive descent** turns each rule into a function. The function reads its keywords, and it calls another function for each inner rule:

```rust
fn delete(&mut self) -> Result<Delete> {
	self.expect_keyword("DELETE")?;
	self.expect_keyword("FROM")?;
	let table = self.changed_table()?;
	let filter = self.optional_expression("WHERE")?;
	self.refuse(&["RETURNING"], "RETURNING")?;
	Ok(Delete { table, filter })
}
```

The parser never goes back. The next token, and sometimes the two after it, always tells it which rule comes next. So the time grows only in proportion to the length of the text.

SQLite works in another way. A program called **Lemon** reads the grammar and generates a table with 600 states and 412 rules. A small loop then follows this table. The grammar file is easy to read, and Lemon reports rules that contradict each other. The price is a second tool, and error messages like `near "FROM": syntax error`. Turso started with a port of Lemon, but now it has a parser written by hand, like ours.

## Algorithm 3. Pratt parsing for expressions

Recursive descent has a problem with operators. It would need one rule for each level of precedence, and SQL has 11 levels. The number `1` would go through 11 functions before one of them reads it. In 1973, Vaughan Pratt found a shorter way. One loop is enough if each operator has a number for its **strength**:

| Strength | Operators |
|---------:|-----------|
| 1 | `OR` |
| 2 | `AND` |
| 3 | `NOT x` |
| 4 | `=`, `<>`, `IS`, `LIKE`, `GLOB`, `BETWEEN`, `IN`, `ISNULL`, `NOTNULL` |
| 5 | `<`, `<=`, `>`, `>=` |
| 6 | `&`, `\|`, `<<`, `>>` |
| 7 | `+`, `-` |
| 8 | `*`, `/`, `%` |
| 9 | `\|\|` |
| 10 | `COLLATE` |
| 11 | `-x`, `+x`, `~x` |

Look at the expression `1 + 2 * 3`. The operators `+` and `*` both want the operand 2. The stronger one gets it. The whole algorithm is this:

```rust
let mut left = self.operand()?;
while let Some(infix) = self.peek_infix()?
	&& infix.strength() >= weakest
{
	left = self.infix(left, infix)?;
}
Ok(left)
```

(This is shortened a little.)

`weakest` is the smallest strength that this call may take. For the right side of an operator, `infix` calls the same function with `strength + 1`. A weaker operator ends the inner loop, and the caller then uses the result as its left side.

Watch it at work:

```console
python labs/lesson05_pratt.py "1 - 2 * 3 - 4"
```

```text
operand 1
- has 7, and 1 is needed: take it
  operand 2
  * has 8, and 8 is needed: take it
    operand 3
    - has 7, but 9 is needed: return 3
  now we have (2 * 3)
  - has 7, but 8 is needed: return (2 * 3)
now we have (1 - (2 * 3))
- has 7, and 1 is needed: take it
  operand 4
  the text ends: return 4
now we have ((1 - (2 * 3)) - 4)
the text ends: return ((1 - (2 * 3)) - 4)
((1 - (2 * 3)) - 4)
```

**Why `strength + 1`?** The second minus has the same strength as the first one. With `+ 1`, it is too weak for the right side of the first minus, so we get `(1 - 6) - 4`. That is -9. Without `+ 1`, the result would be `1 - (6 - 4)`, which is -1. Operators that group from the right, such as `^` in many languages, need exactly this other version. SQL has none.

### Operators with an unusual form

- **Prefix operators** belong to `operand`. After `NOT`, it reads an expression with strength 3. So `NOT a = 1` means `NOT (a = 1)`, and `-a || b` means `(-a) || b`.
- **`BETWEEN`** contains the word `AND`. In `a BETWEEN 1 AND 2 AND b`, the first `AND` belongs to `BETWEEN`. So the lower limit is read with a strength above `AND`.
- **`NOT` in the middle**, as in `a NOT LIKE b`, takes one more word to decide. The tree has no node for it. It is the same as `NOT (a LIKE b)`.

Some results are a surprise even for people who have used SQL for years:

| You write | SQLite and liteRust read | Result |
|-----------|--------------------------|-------:|
| `3 > 2 > 1` | `(3 > 2) > 1` | 0 |
| `2 = 2 = 2` | `(2 = 2) = 2` | 0 |
| `1 \|\| 2 * 3` | `(1 \|\| 2) * 3` | 36 |
| `5 & 3 = 1` | `(5 & 3) = 1` | 1 |

In C, the last one means `5 & (3 = 1)`, a famous mistake in the design of C.

## The tree has fewer forms than the text

SQL often has several spellings for one meaning. The parser chooses one of them:

| Spelling | Tree |
|----------|------|
| `a == b` | `a = b` |
| `a ISNULL` | `a IS NULL` |
| `a NOT NULL`, `a NOTNULL` | `a IS NOT NULL` |
| `a IS DISTINCT FROM b` | `a IS NOT b` |
| `a NOT IN (1, 2)` | `NOT (a IN (1, 2))` |
| `LIMIT 5, 10` | `LIMIT 10 OFFSET 5` |
| `REPLACE INTO` | `INSERT OR REPLACE INTO` |

Each line here is a case that the code in step 6 does not need. But be careful: two forms must really mean the same. `a IS TRUE` looks like `a = 1`, but `5 IS TRUE` is true and `5 = 1` is not. So the tree has its own node for `TRUE`.

The parser does not check names. `SELECT nothing FROM nowhere` has a perfect tree. To look up tables is the job of the next layer, so the parser needs no database, and it is easy to test.

## The stack is a limit too

Each open parenthesis is one more call of the same function. What happens with a million of them? The program runs out of stack space and ends at once. In Rust, this is not a panic, so nothing can catch it. For a server, one text could stop the work of everybody.

So the parser counts, and it answers "not supported" after 100 levels. There are two numbers, because a tree can become tall in two ways:

- **`depth`** counts the calls that are open now, as in `((((1))))`.
- **`height`** is the height of the finished tree. In `1 + 1 + 1 + 1`, the loop never goes deeper, but each new node is above the last one. The code that frees or prints the tree calls itself for each level.

My first limit was 200, and all tests were green. Then I tried the real program: 199 levels of `CASE` ended with a stack overflow. Tests run in threads with 2 MiB of stack, but the main thread has only 1 MiB on Windows. The parser also needed up to 8 KiB for each level. A large function with a `match` reserves space for the variables of all its branches, at least in a debug build. With one small function for each branch, a level needs less. Now 100 levels use a little more than half of the stack at most, and a test starts the real program to check it.

SQLite allows 1,000 levels, because its table-driven parser keeps its own stack on the heap. Turso allows 100, for the same reason as we do.

## Rust ideas in this step

**`Box` makes the type finite.** An `Expr` contains other expressions. Without a pointer, its size would be infinite. `Box<Expr>` has the size of one pointer. A `Vec<Expr>` also works, because it keeps its items on the heap.

**The compiler knows all cases.** `Expr` is an enum, and `print.rs` matches on it without `_`. When a later step adds a variant, each `match` that forgets it is a compile error.

**Tokens borrow from the text.** `Token<'sql>` has a lifetime. A `Word` is only a pointer into the SQL text, so the lexer does not copy names. Only a text in quotes must be a new `String`, because `''` becomes `'`.

**The type of an unsupported feature.** `Error::Unsupported` and `Error::Syntax` are different promises. The first one says "this is SQL, but liteRust does not have it". For someone who tries things out, that is a much better answer than "wrong". It is also useful in tests, as you will see now.

## How this step is tested

A parser is hard to test by hand, because every example comes from the same head as the code. SQLite has another head.

**The main test** makes 8,000 random expressions. Most of them have no parentheses, so everything depends on the strengths. liteRust prints each one with parentheses, and SQLite runs both versions on the same rows. The results must be equal.

Two different trees often have the same result, for example `(a AND b) AND c` and `a AND (b AND c)`. So the test also compares the bytecode that `EXPLAIN` shows for both versions. That is much stricter.

| Test | What it proves |
|------|----------------|
| `parentheses_do_not_change_what_sqlite_computes` | The main test |
| `damaged_statements_are_valid_exactly_when_sqlite_accepts_them` | 20,000 statements with missing, extra, or wrong words. Both parsers must agree whether each one is valid |
| `keywords_are_names_in_the_same_places_as_in_sqlite` | All 147 keywords in 26 places where a name can be |
| `literals_have_the_value_that_sqlite_gives_them` | Numbers, texts, and blobs, compared bit by bit |
| `column_definitions_match_table_info` | Names and types are the ones that SQLite reads from the same `CREATE TABLE` |
| `random_text_does_not_panic` | 20,000 texts without any sense |
| `deep_expressions_are_an_error_and_not_a_stack_overflow` | 100,000 levels of nine kinds |
| `the_deepest_expressions_fit_on_the_stack_of_the_program` | The same with the real program |

If liteRust answers "not supported", the test skips the text, because we make no promise about it.

These tests found mistakes that I would not have looked for. The lexer had a panic for text that starts with `é`. In SQLite, `CAST` is a name in `SELECT 1 AS cast`, but not in `SELECT cast`. `CONSTRAINT k` is valid without any constraint after it. My list of reserved words also had no `WHERE` at first. I saw that one while I read the output, and the keyword test now covers it.

**Planted bugs.** The list has 78 bugs for the new code, and the tests notice all of them. In the first run, with 75 bugs, they missed 15. The most important one was a parser that forgets the word `UNIQUE` in `CREATE UNIQUE INDEX`. My test printed the tree, parsed the text again, and compared the two trees. Both had lost the word, so they were equal. A round trip cannot find what is lost on the first way. Now each kind of statement also has a fixed expected text. One more survivor showed a condition in the lexer that never made a difference, so I deleted it.

**An independent review.** A second reader compared about 54,000 more statements with SQLite and found no mistake in the strengths. It did find some in the corners:

- **A panic in the error message.** The mark `^` was placed with a format width, and Rust panics if the width is larger than 65,535.
- **`count(*) over FROM t`** was refused as a window function. Here `over` is only an alias.
- **`CREATE TABLE t(a INT) STRICT,`** was accepted with the comma at the end, and valid SQL such as `UNION` after `VALUES` was called a syntax error.

## What is missing

Some differences to SQLite are left on purpose:

- **A name in double quotes is always a name.** SQLite turns it into a text if there is no such column.
- **`TRUE` is always the value.** If a table has a column called `true`, SQLite uses the column. The parser does not know the tables.
- **An expression can have 100 levels**, so a chain of 100 `OR`s is too long.

The parser covers what later steps need. It has no subqueries, `WITH`, `UNION`, outer joins, window functions, parameters, foreign keys, views, or triggers.

## Compare with Turso

The parser is in [`sqlite/parser/src`](https://github.com/tursodatabase/turso/tree/8f48234efdc304a38ef53735082b6666cbe9221c/sqlite/parser/src), and the tree is in [`ast/lib.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/ast/lib.rs):

- **`parse_expr`** checks the depth, and **`parse_expr_inner`** is the Pratt loop.
- **`current_token_precedence`** is our `strength`. Its numbers start at 0, but the order is the same.
- **`parse_expr_operand`** is our `operand`.
- **`last_expr_height`** has the same job as our `height`. The comment at **`MAX_EXPR_DEPTH`** tells the same story about the stack as this lesson.
- **`parse_between_expr`** reads the lower limit with the strength of `BETWEEN` itself. Compare it with our version in exercise 4.
- **`keyword_or_id_token`** finds keywords in the lexer. A macro generates a fast `match`, while we compare strings one after the other. Our way is slower, but an SQL text is short.

## Exercises

1. Write down the tree of `a OR b AND NOT c = 1 + 2`. Then check it with `literust parse`.

	<details><summary>Answer</summary>

	`(a OR (b AND (NOT (c = (1 + 2)))))`. The operators come in the order of their strength, from weak to strong, so each one contains all that follow.

	</details>

2. SQLite reads `1 + NOT 2 = 3` as `1 + (NOT (2 = 3))`, although `+` is much stronger than `NOT`. Why?

	<details><summary>Answer</summary>

	Strength decides between two operators that want the same operand. Here nothing is between `+` and `NOT`. After `+` there must be an operand, and it starts with `NOT`. Then `NOT` reads its own operand and accepts all operators from strength 4, so it takes `= 3` too.

	</details>

3. Change the lab so that `-` groups from the right. What does `1 - 2 - 3` give then?

	<details><summary>Answer</summary>

	Call `operators` with `strength` instead of `strength + 1` for this operator. The result is `(1 - (2 - 3))`, which is 2 instead of -4.

	</details>

4. What happens with `a BETWEEN 1 OR 2 AND 3`? Think first, and then try it in liteRust and in SQLite.

	<details><summary>Answer</summary>

	Both report a syntax error. The lower limit cannot contain `OR`, because `OR` is weaker than `AND`. With parentheses, `a BETWEEN (1 OR 2) AND 3` is valid.

	</details>

5. Add the operator `REGEXP` to the parser. Which places must change?

	<details><summary>Answer</summary>

	A variant in `LikeOp`, one line in `peek_infix`, and one in `print.rs`. The compiler shows you the last one. The strength is already right, because all variants of `Infix::Like` share it. Two tests also expect "not supported" for this operator.

	</details>

6. The statement `SELECT "nme" FROM users` has a typing error, but SQLite does not report it. Why? What does it return?

	<details><summary>Answer</summary>

	There is no column `nme`, so SQLite reads the name in double quotes as a text. It returns `nme` once for each row. Without the quotes, it reports an error. This is why `print.rs` uses quotes only for names that need them.

	</details>

## Read more

- [SQLite's expressions](https://www.sqlite.org/lang_expr.html), with the official list of operators
- [Quirks, caveats, and gotchas in SQLite](https://www.sqlite.org/quirks.html), including double-quoted texts and keywords as names
- [Simple but powerful Pratt parsing](https://matklad.github.io/2020/04/13/simple-but-powerful-pratt-parsing.html), a clear explanation in Rust
- [The Lemon parser generator](https://www.sqlite.org/lemon.html), the tool behind SQLite's parser
