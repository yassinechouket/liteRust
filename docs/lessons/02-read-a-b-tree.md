# Lesson 2. Read a B-tree

After this lesson, you can explain how a database finds one row among a million by reading three pages. You can also follow that search by hand in a real file.

Lesson 1 decoded single pages and rows. This step connects them, so liteRust can now read whole tables.

| File | Job |
|------|-----|
| [`src/format/cell.rs`](../../src/format/cell.rs) | One entry of a B-tree page |
| [`src/pager.rs`](../../src/pager.rs) | Reads page N from the file |
| [`src/btree.rs`](../../src/btree.rs) | The cursor: search, and walk over the rows in order |
| [`src/schema.rs`](../../src/schema.rs) | The list of tables, which is itself a table |
| [`src/database.rs`](../../src/database.rs) | Opens a file and finds a table by its name |
| [`src/main.rs`](../../src/main.rs) | The `tables`, `dump`, and `find` commands |

## Try it first

Create a database with a million users, then delete 999 of them. The script does both:

```console
python labs/lesson02_tree.py
cargo run -q -- tables labs/tree.db
cargo run -q -- find labs/tree.db users 777777
cargo run -q -- find labs/tree.db users 500001
cargo run -q -- dump labs/tree.db users
```

The first three `literust` commands print this. Another version of SQLite may choose other page numbers.

```text
name           root page  levels       rows
sqlite_schema          1       1          2
users                  2       3     999001
notes                  3       1          2

pages  2 -> 5372 -> 5503
777777  (NULL, 'user number 777777', 87)

no row 500001, the next one is 501000
```

The file has 7,083 pages. The search for row 777,777 read three pages of the tree.

## The problem

You have a million rows and want the one with rowid 777,777. The disk gives you one page of 4,096 bytes at a time, and each read is slow. These designs all have a problem:

| Design | Find one row | Problem |
|--------|--------------|---------|
| Unsorted list | Read every page | 7,056 pages for this table |
| Sorted file | Binary search | An insert in the middle moves everything after it |
| Hash table | About 1 page | It cannot return rows in order, or find "the next larger" |
| Binary tree | About 20 steps | Each step can be a different page |

The number 20 is important. With one yes-or-no comparison at a time, you need about log2(1,000,000) = 20 comparisons, and no design avoids that. But you can choose **where** the 20 comparisons happen. A B-tree puts many of them inside one page, so 20 comparisons need only three page reads.

## The structure

A table B-tree has two kinds of pages:

- **Leaf pages** hold the rows, sorted by rowid.
- **Interior pages** hold only directions: child pages, and the rowids that separate them.

```text
               [ 40 | 90 ]                      interior page
              /     |     \
   [7 21 40]     [55 90]     [91 120]           leaf pages
```

The key 40 means: "the left child holds the rowids up to and including 40". The largest rowids have no key of their own. They are in the **right child**, which the page header names.

The cells look like this:

```text
table leaf      | record length | rowid | record ... | first overflow page |
                     varint       varint                4 bytes, if needed

table interior  | left child | rowid |
                   4 bytes     varint
```

### Why the tree is so flat

An interior cell needs about 7 bytes, plus 2 bytes for its pointer. Hundreds of them fit on one page. The number of children per page is called the **fan-out**. These are the real numbers from `tree.db`:

| Level | Pages | Entries on each page |
|-------|------:|----------------------|
| Root | 1 | 18 children |
| Interior | 18 | about 400 children |
| Leaves | 7,056 | about 142 rows |

A tree of this kind with three levels can hold about 400 x 400 x 142 = 23 million rows. One more level gives 9 billion. That is why a real tree almost never has more than five levels.

This is also why SQLite stores rows only in the leaves of a table. Rows in the interior pages would take space from the keys, so the fan-out would drop and the tree would be deeper.

## Algorithm 1. Binary search inside a page

Page cells can be anywhere on the page, but the array of 2-byte pointers after the header is sorted by key. This makes binary search possible even though the cells have different sizes.

`Node::lower_bound` returns the first cell whose rowid is **not smaller** than the target:

```rust
let (mut low, mut high) = (0, self.cells());
while low < high {
	let middle = usize::midpoint(low, high);
	if self.rowid(middle)? < rowid {
		low = middle + 1;
	} else {
		high = middle;
	}
}
Ok(low)
```

The loop keeps one promise, called an **invariant**. All cells before `low` are smaller than the target, and all cells from `high` onward are not. When `low` and `high` meet, that point is the answer.

The function never answers "not found". It answers "here, or this is where it would be". This one answer works for three cases:

- On a leaf, it is the row, or the next larger row.
- On an interior page, it is the child to visit. Rowid 40 goes to the child with key 40, because that child holds the rowids up to and including 40.
- If every key is smaller, it is the number of cells. On an interior page, that position is the right child.

## Algorithm 2. Go down from the root

The search repeats the same two steps on each level: find the position, and go to that child.

```rust
let mut next = Some(self.root);
while let Some(page) = next {
	let level = self.descend(pager, page)?;
	level.position = level.node.lower_bound(rowid)?;
	next = level.node.child(level.position)?;
}
```

This is the search for 777,777 in `tree.db`:

| Page | Comparisons, at most | Result |
|------|---------------------:|--------|
| 2, the root | 5 | Key 791,690 is the first one that is not smaller. Go to page 5372 |
| 5372, interior | 9 | Key 777,872 is the first one that is not smaller. Go to page 5503 |
| 5503, leaf | 8 | Rowid 777,777 is on this page |

## Algorithm 3. Visit all rows in order

`dump` must visit the leaves from left to right. The pages have no link to their neighbour, so the cursor remembers how it came down. It keeps a stack of `(page, position)` pairs, from the root to the leaf:

```rust
struct Position {
	path: Vec<Level>,      // each Level has a node and a position
	rowid: Option<i64>,    // None: not on a row
	// ...
}
```

(`TableCursor` holds a `Position` and the pager. Lesson 7 explains why they are separate.)

To get the next row, `advance` adds 1 to the position on the leaf. Then `settle` repairs the path until it points to a row again. Each turn of its loop has three cases:

```text
nothing left on this page?      go up, and add 1 to the position in the parent
an interior page?               go down to the child at this position
a leaf?                         stop, this is the row
```

This is an in-order walk of a tree. A recursive function would be shorter, but it cannot pause after each row and give control back to the caller. The explicit stack can.

**The cost.** Most steps only add 1 to a number. In `tree.db`, the cursor needs a new leaf once in about 142 rows. A full scan reads each page of the tree once.

**The same loop finishes a search.** Rowid 500,001 was deleted, and so were the 998 after it. Look at the page where row 500,000 lives:

```text
key in the parent for this leaf:   500,965      the row with this rowid is deleted
last row on this leaf:             500,000
```

The search for 500,001 ends on this leaf, after its last row. That is a position without a row. `settle` goes up, then down into the next leaf, and stops at 501,000. The deleted key in the parent is not a mistake. A key only promises that nothing larger is in the child, so SQLite does not have to update the parent on every delete.

## Algorithm 4. Rows that are larger than a page

The table `notes` has a row with a text of 20,000 bytes, and a page has 4,096. SQLite keeps the start of the record on the leaf and puts the rest into a linked list of **overflow pages**. Each one starts with the 4-byte number of the next page, and 0 means the end.

```text
leaf page 3                page 3531          page 3532               page 3534
+------------------+      +------------+     +------------+          +---------+
| ... 3,641 bytes  | ---> | next: 3532 | --> | next: 3533 | --> ... | next: 0 |
| of the record    |      | 4,092 bytes|     | 4,092 bytes|          | 4,092   |
+------------------+      +------------+     +------------+          +---------+
```

How many bytes stay on the leaf? This is the rule, where `U` is the usable size of a page and `P` is the length of the record:

```text
X = U - 35                          the most that a leaf cell keeps
M = (U - 12) * 32 / 255 - 23        the least that it keeps after a split
K = M + (P - M) % (U - 4)           fill the overflow pages, keep the remainder

P <= X           keep everything
P > X, K <= X    keep K bytes
P > X, K > X     keep M bytes
```

For our row, `U` is 4,096 and `P` is 20,009. `M` is 489, and `K` is 489 + 19,520 % 4,092 = 3,641. The other 16,368 bytes fill exactly four overflow pages, so no byte is lost at the end of the chain. That is the purpose of `K`.

The rule exists for a second reason. Because a large row leaves only a part on the leaf, many rows still fit on one page, and the tree stays flat. SQLite can also read the first columns without a visit to the overflow pages. That is why it helps to put large columns last in a table. Our cursor always reads the whole record.

Every reader must calculate exactly the same number, because the file does not store it.

## The list of tables is a table

How does `find` know that `users` starts at page 2? It reads the table `sqlite_schema`, whose tree always starts at page 1:

| type | name | tbl_name | rootpage | sql |
|------|------|----------|---------:|-----|
| table | users | users | 2 | CREATE TABLE users(...) |
| table | notes | notes | 3 | CREATE TABLE notes(...) |

One fixed location is enough to find everything else, and the code that reads tables also reads the schema. The columns of `users` are stored nowhere else. SQLite parses the text in `sql` when a connection first uses the database. We can do the same after step 5.

Until then, `dump` shows the **stored** values, which are not always what `SELECT` returns:

- The `id` of every user is `NULL`. An `INTEGER PRIMARY KEY` is another name for the rowid, which is already in the cell. SQLite does not store it twice.
- A `REAL` column can show an integer, as exercise 5 of lesson 1 explains.
- After `ALTER TABLE ... ADD COLUMN`, the old rows are shorter than the new ones. SQLite does not rewrite them. It adds the default value when it reads them, so the command is fast on a table of any size.
- A virtual generated column is missing, because SQLite calculates it for each query.

## Damaged files

A file can be damaged by a bad disk, or written by an attacker. The tree adds a new danger, because pages point to other pages, and those pointers can form a loop.

| Damage | Without a check | Our check |
|--------|-----------------|-----------|
| A child points back to its parent | The path grows until memory is full | A path has at most 20 levels |
| Two pointers lead to the same page | Rows appear twice | Rowids must always grow |
| Overflow pages form a loop, and the length is huge | One row in a small file uses 2 GB of memory | A record cannot be larger than the file |
| A record header claims millions of columns | Each byte of the header becomes a value of 32 bytes | A header has at most 98,307 bytes, as in SQLite |
| A pointer leads to a page of another kind | Wrong rows | The page type must fit |

Some data is not damaged, but we cannot read it correctly yet. If the `-wal` file has data, newer rows may be there. Step 8 adds this. If a program crashed during a transaction, the database file can hold half of its changes, and the `-journal` file is needed to undo them. liteRust refuses such a database, because an error is better than wrong rows. It also refuses UTF-16 databases and text that is not valid UTF-8.

## Rust ideas in this step

**A cell borrows its page.** `LeafCell<'page>` holds a slice of the page and copies nothing. The lifetime tells the compiler that the cell must not outlive the page. In C, the same mistake compiles and reads freed memory.

**`Option` as the state of the cursor.** `rowid: Option<i64>` says whether the cursor is on a row. SQLite allows every `i64` as a rowid, including -1 and 0, so no number is free to mean "no row".

**One function, two results.** `seek` returns `Result<bool>`. The `bool` answers "is there such a row?", and the error means that the question could not be answered. A missing row is a normal answer and not an error.

**A visible lifetime in the API.** `TableCursor<'db>` borrows the database. You cannot close the database while a cursor is still open.

**The compiler can forbid sharing.** `read_page` takes `&self`, so that many cursors can use one pager. In the first version, it read through a `&File`, which Rust allows. That version compiled and passed every test, but it had a bug. A read has two steps: move the position in the file, then read. If a second thread moves the position between the two steps, the first thread gets the wrong page. A review ran two scans on two threads, and one table returned rows of the other table without an error.

The file is now inside a `RefCell`, which is not `Sync`. Sharing a `Database` between threads is no longer a hidden bug, because it does not compile. A documentation test in `database.rs` checks that.

## How this step is tested

Real SQLite is again the judge.

| Test | What it proves |
|------|----------------|
| `scans_match_sqlite` | Tables with random rowids, large values, and deleted rows give the same rows, with page sizes from 512 to 65,536 |
| `records_of_every_size_match_sqlite` | Each blob size from 0 to 2,099 bytes, with and without reserved space, and sizes near the limits of a 4,096-byte page |
| `seek_finds_every_row_or_the_next_one` | 6,014 searches agree with Rust's `BTreeMap`, including the rows after a gap |
| `schema_matches_sqlite` | 67 tables, indexes, views, and triggers match `sqlite_schema` |
| `damaged_trees_are_errors` | 14 kinds of damage are reported as corruption |
| `trees_have_the_same_depth_limit_as_in_sqlite` | SQLite and liteRust both read a tree with 20 levels and both reject one with 21 |
| `random_damage_never_panics_or_hangs` | 1,500 randomly damaged files give rows or an error |

Two more checks looked for mistakes in the tests themselves.

**Planted bugs.** As in lesson 1, I planted bugs one at a time. The first run had 68, and 7 of them survived. The most common reason was that two checks overlapped. For example, one test pointed a child to an index page and expected an error. Without the check for the page type, the scan still failed a moment later, because the index page did not contain a valid record. The test passed, but it did not test the check. The test now also has a leaf that is correct except for its type, so only that check can reject it. The final list has 81 bugs, and the tests catch all of them.

**An independent review.** A second reader ran experiments against the finished code and found problems that no test had looked for:

- The bug with two threads, which is described above.
- A database behind a symbolic link hid its `-wal` file, so old rows appeared without a warning.
- `tables` read the whole schema again for each table. With 4,000 tables, it needed 27 seconds. It now reads the schema once and needs 0.2 seconds.

Tests answer only the questions that you ask. A reader with other questions finds other bugs.

## Compare with Turso

Open [`btree.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/storage/btree.rs) and search for these names:

- **`PageStack`** is our `path`. It also has a limit of 20 levels, `BTCURSOR_MAX_DEPTH`. Its position counts from -1, and the right child has the special position `cell_count + 1`. In our cursor, the right child is simply the last position.
- **`tablebtree_move_to`** goes down the tree, as `seek` does. It can stop in the middle, because a page may still be on its way from the disk. It therefore saves the state of the search in `seek_state`. Our loop waits for the page, so its state stays in local variables.
- **`get_next_record`** does the job of `settle`. It also handles indexes, where interior pages hold real entries that must be visited on the way up.
- **`process_overflow_read`** follows the overflow pages. It reserves memory up to a limit before it reads, because the length in the file can be wrong. We compare the length with the file size.
- **The page cache.** Turso asks its cache before it reads the file. Our `Pager` reads the file each time, and step 3 changes that.

## Exercises

1. This is the first cell of page 2 in `tree.db`: `00 00 01 d7 83 db 0e`. What does it say?

	<details><summary>Answer</summary>

	The first 4 bytes are the left child, `0x1d7` = 471. The rest is the varint 3 x 16,384 + 91 x 128 + 14 = 60,814. So the rows with rowids up to 60,814 are below page 471. Check it with `find labs/tree.db users 60814` and `find labs/tree.db users 60815`. Only the first path contains page 471.

	</details>

2. A record has 5,000 bytes, and the page size is 4,096 with no reserved space. How many bytes stay on the leaf, and how many overflow pages does it use?

	<details><summary>Answer</summary>

	`M` is 489, and `K` is 489 + (5,000 - 489) % 4,092 = 489 + 419 = 908. This is not more than 4,061, so 908 bytes stay on the leaf. The other 4,092 bytes fill exactly one overflow page.

	</details>

3. How many levels does a table like `users` need for one billion rows?

	<details><summary>Answer</summary>

	Four. Three levels hold about 400 x 400 x 142 = 23 million rows, and four levels hold about 9 billion. A table that is 1,000 times larger needs only one more page read.

	</details>

4. In `Node::lower_bound`, change `< rowid` to `<= rowid`, and run `find labs/tree.db users 777777`. What happens, and why?

	<details><summary>Answer</summary>

	It prints `no row 777777, the next one is 777778`. The search now returns the first cell that is **larger** than the target, so it always steps over the row that it should find. `dump` still works, because a scan never uses the search. This is why a test for scans is not enough.

	</details>

5. `find labs/tree.db users 1000001` prints `no row 1000001, and no row after it`. Which position does the search have on each of the three pages before `settle` runs?

	<details><summary>Answer</summary>

	The position equals the number of cells on every page, because every key is smaller. On the root and on the interior page, this is the right child. On the leaf, it is the place after the last row. `settle` goes up three times, the path becomes empty, and the cursor is not on a row.

	</details>

## Read more

- [B-tree pages](https://www.sqlite.org/fileformat2.html#b_tree_pages), section 1.6 of the file format
- [Overflow pages](https://www.sqlite.org/fileformat2.html#cell_payload_overflow_pages), section 1.7
- [The schema table](https://www.sqlite.org/fileformat2.html#storage_of_the_sql_database_schema), section 2.6
- [Rowid tables](https://www.sqlite.org/rowidtable.html), which explains `INTEGER PRIMARY KEY`
