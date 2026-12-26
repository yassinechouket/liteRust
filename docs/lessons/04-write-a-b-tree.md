# Lesson 4. Write a B-tree

After this lesson, you can explain how a table stays fast while rows come and go, and why a tree of this kind always has all its leaves at the same depth.

liteRust can now add, replace, and delete rows. Real SQLite opens the result and finds no error.

| File | Job |
|------|-----|
| [`src/btree/write.rs`](../../src/btree/write.rs) | `create`, `insert`, and `delete`, with overflow pages |
| [`src/btree/balance.rs`](../../src/btree/balance.rs) | Splits, merges, and a root that grows and shrinks |
| [`src/format/page.rs`](../../src/format/page.rs) | Puts cells on a page |
| [`src/pager.rs`](../../src/pager.rs) | New: `rollback` forgets all changes since the last commit |
| [`examples/tree.rs`](../../examples/tree.rs) | Prints a tree while it changes |

There is no new command. SQL comes in step 5, and `INSERT` in step 7.

## Try it first

The example prints a small tree each time that its pages change. Each page has space for four rows:

```console
cargo run --release --example tree -- labs/built.db
```

```text
insert 1
  page 2 [1]
insert 5
  page 2 [3]
      page 3 [1, 2, 3]
      page 4 [4, 5]
insert 9
  page 2 [4, 7]
      page 3 [1, 2, 3, 4]
      page 4 [5, 6, 7]
      page 5 [8, 9]
insert 13
  page 2 [4, 8, 11]
      page 3 [1, 2, 3, 4]
      page 4 [5, 6, 7, 8]
      page 5 [9, 10, 11]
      page 6 [12, 13]
delete 10
  page 2 [4, 8]
      page 3 [1, 2, 3, 4]
      page 4 [5, 6, 7, 8]
      page 5 [9, 12, 16]
delete 5
  page 2 [4]
      page 3 [1, 2, 3, 4]
      page 4 [8, 12, 16]
delete 1
  page 2 [4, 8, 12, 16]
```

Follow page 2, the root. It starts as a leaf, becomes an interior page with keys, and is a leaf again at the end. Its number never changes.

The command also writes a table with 100,000 rows. Let SQLite check it:

```console
python -c "import sqlite3; print(sqlite3.connect('labs/built.db').execute('PRAGMA integrity_check').fetchone())"
```

It prints `('ok',)`. No line of SQLite's code was used to write that file.

## The problem

A search is fast only if two things are true:

1. **All leaves have the same depth.** Otherwise, some rows need many more page reads than others.
2. **Pages are reasonably full.** Otherwise, the file and the number of reads grow without a reason.

Every insert and every delete can break the second rule. The work that repairs it is called **balancing**. It must be cheap, because it can happen at any insert.

The trick is where a B-tree grows. A simple binary tree grows at the bottom, so a sorted input makes it a long chain. A B-tree grows **at the top**. A full page never gets a child below it. It is split into two pages next to each other, and the parent gets one more key. When the root is split, all leaves move down one level together. That is why they always have the same depth.

## Algorithm 1. Put a cell on a page

A page grows from both ends. The pointers start after the header, and the cells start at the end:

```text
| header | pointers ---> |      gap      | <--- cells |
```

If the gap is large enough, an insert does three things:

1. Copy the cell to the end of the gap.
2. Move the pointers after the new position by 2 bytes, and write the new pointer.
3. Update the number of cells and the start of the cell area in the header.

The other cells do not move. Only the pointers must be sorted, and they are small. This design is called a **slotted page**, and most databases use it.

### Holes, and how to remove them

A delete leaves a hole between the cells. SQLite does not close it at once. It links the holes into a list of **free blocks**. A hole of less than 4 bytes is too small for a list entry, so SQLite only counts it as a **fragment**. A later insert can use a free block again. When the space is enough but no single hole is, SQLite packs all cells together. That is called **defragmentation**.

liteRust does something simpler. After a delete, it writes the whole page again, without holes:

```rust
for cell in cells {
	content_start -= cell.len();
	page[content_start..content_start + cell.len()].copy_from_slice(cell);
	write_u16(page, pointer, content_start);
	pointer += 2;
}
```

This copies at most one page of memory, which is cheap next to a write to a disk. In return, there is no list of free blocks that could be wrong. Pages from SQLite can still have holes, and the first change that needs their space removes them.

## Algorithm 2. Share cells between neighbours

What if the cell does not fit? The simple answer is to split the page into two halves. SQLite does better. It takes the page and up to two of its neighbours, puts all their cells into one list, and deals them out again:

```text
parent        [ 40 | 90 ]                     [ 35 | 60 ]
             /     |     \                   /     |     \
  [ 7 21 35 40 ] [ 60 90 ] [ 91 ]     [ 7 21 35 ] [ 40 60 ] [ 90 91 ]
        ^ too full
```

Here each page has space for three rows. The neighbours can take the extra row, so no new page is needed.

`distribute` decides which cells go where. It works in two passes:

1. **Fill from the left.** Put cells on the first page until it is full, and then start the next one. This gives the smallest number of pages. The last page may be almost empty.
2. **Even out from the right.** Move cells from the left page to the right one, as long as the right one does not become the larger of the two. Then do the same with the next pair to the left.

The second pass looks like decoration, but it is not. I removed it and inserted 100,000 rows in descending order. The tree needed 99,504 leaves instead of 1,353, almost one for each row. Without the second pass, the first page is always completely full. The next smaller rowid goes to exactly that page, which must split again.

### What goes up to the parent

After the cells have moved, the old keys in the parent are wrong. Each pair of neighbours needs a new one. Here leaves and interior pages are different:

- **Leaves:** the key is a **copy** of the last rowid on the left page. The row stays on its leaf.
- **Interior pages:** the key **moves** up. The cell between two pages leaves its level, and its child becomes the right child of the left page. In the other direction, the old key of the parent moves down into the list before the cells are dealt out.

This comes from the kind of tree. In a table tree, only the leaves have rows, and the keys above are only signs on the way. The first kind of split loses nothing if the sign is a copy. On an interior page, each key belongs to exactly one child, so a copy would need a child that does not exist.

### Up to the root

The parent now has another number of keys. It can be too full or too empty itself, so the same work starts again there:

```rust
while let Some(Ancestor { page, position }) = ancestors.pop() {
	if size <= capacity && size * 3 >= capacity {
		return draft.write(pager);
	}
	let parent = Draft::read(pager, page, draft.tree)?;
	draft = share_cells(pager, parent, position, draft)?;
}
store_root(pager, draft, levels)
```

(This is shortened a little.)

**The cost.** The loop runs at most once for each level, and a tree of 23 million rows has three. Most inserts do not even start it, because the cell fits into the gap.

## Algorithm 3. The root stays where it is

The table `sqlite_schema` stores the number of the root page, so the root cannot move. This makes both directions a little unusual:

- **The tree grows.** All cells of the root move to a new page. The root keeps only a pointer to it. Then the new page is split like any other page.
- **The tree shrinks.** When the root has only one child, the child's cells move into the root, and the child is free.

Page 1 has a special case. It is the root of `sqlite_schema`, and it starts with the database header, so it has 100 bytes less than its child. The cells of the child may not fit. Then the root stays an interior page without any key and with one child. That looks like a mistake, but the format allows it, and SQLite does the same.

## Algorithm 4. When is a page too empty?

After a delete, a page is balanced if less than **one third** of it is used. Why not one half, as in many books?

Think of a page that is exactly half full. A delete would merge it with a neighbour, and the next insert would split it again. Each change then moves the cells of several pages. With a gap between the two limits, a page needs many changes before it must move again. The price is some empty space. SQLite and Turso use the same limit.

A deleted rowid can stay in the parent as a key. A key only promises that nothing larger is in the child, as lesson 2 showed with row 500,965.

## Records that need more than a page

`insert` calculates how many bytes stay on the leaf, with the rule from lesson 2. It writes the rest to overflow pages, which it gets from the freelist of lesson 3. `delete` and `insert` with an existing rowid follow the old chain and free its pages first.

Two small rules are easy to miss:

- A cell never uses less than 4 bytes, even if its record is shorter. SQLite writes 4 bytes of free block data into the hole when it deletes the cell.
- The chain of a damaged file can have a loop. A page that is freed twice would later belong to two records. So the code collects the whole chain first, and looks for pages that appear twice.

## All or nothing

A split changes several neighbours and their parent. If a read fails in the middle, the tree has new pages, and a parent that does not know them. Nobody may commit that.

So `insert` and `delete` promise: after an error, all changes since the last commit are gone. The pager makes this easy, because the file has not been touched yet. `rollback` forgets the changed pages and goes back to the header of the last commit. SQLite also rolls back the whole transaction after some errors, such as a full disk.

## How full are the pages?

The example inserts 100,000 rows in three orders:

```text
100000 rows     leaves   levels   leaves are full
ascending          770        3               89%
descending        1353        3               51%
random             753        3               91%
```

**Random** order is the surprise. If a full page is always split into two halves, pages are about 69% full on average. Because three neighbours share their cells, a page often finds space next door and does not need a split.

**Descending** order is bad. All inserts go to the first page. When it is full, it shares its cells with the two pages to its right. The rightmost of these pages is about half full at that moment. The next split takes place further to the left, so nothing ever fills that page. SQLite gets the same result.

**Ascending** order is by far the most common one, because new rows usually get the next rowid. SQLite and Turso have a shortcut for it, `balance_quick`. When a new row belongs after the very last one, they leave the full page as it is and start a new page with only this row. SQLite needs a file of 683 pages for the same rows, and its leaves are almost 100% full. liteRust uses only the general algorithm.

This has practical value. If your primary key is random, such as a UUID, inserts go to every part of the tree, and the database must read and write many different pages. If the key grows, all inserts go to the same few pages.

## Rust ideas in this step

**Read from the old page while you write the new one.** A page is an `Rc<[u8]>`, so `insert` keeps the old leaf, frees its overflow pages, and changes the tree, all at the same time. Copy on write makes sure that the old bytes stay valid. For the fast path, we want the opposite. `drop(node)` gives up the old page first, so that the pager can change it without a copy.

**A closure for "all or nothing".** `all_or_nothing` takes the change as a closure. Every `?` inside only leaves the closure, so the rollback is in one place, and no error can skip it.

**One type for a page that cannot exist.** While we work on it, a page can be larger than a page. `Draft` holds its cells in a `Vec`, without a limit. The only way back to a real page is through `store`, which checks the size. SQLite keeps the cells that do not fit in a special array of the page, and every function must remember to look there.

**`splice` does it all.** An insert replaces zero cells by one, a replace one by one, and a balance some keys by others. `Vec::splice` covers all of them.

**A pure function in the middle.** `distribute` gets a list of sizes and returns ranges. It knows nothing about pages, so a test can try all 97,656 lists of up to seven small cells.

## How this step is tested

| Test | What it proves |
|------|----------------|
| `random_changes_match_a_btree_map_small_pages` | Six runs with 6,000 random changes on two tables. After each phase, SQLite finds no error and reads the same rows as a `BTreeMap`. The same test runs with large pages and with reserved space |
| `a_database_can_be_built_from_nothing` | liteRust creates up to 1,500 tables without SQLite, so page 1 becomes the root of a real tree, and shrinks again |
| `page_1_can_have_a_single_child` | The special case of page 1 |
| `sqlite_and_literust_can_take_turns` | Both programs change the same table 25 times. Pages with free blocks and fragments are no problem |
| `an_error_undoes_the_whole_transaction` | Reads fail at every possible moment, and the table is always back at the last commit |
| `trees_are_about_as_compact_as_in_sqlite` | At most 15% more pages than SQLite for each of the three orders |
| `damaged_files_never_cause_a_panic` | 3,000 damaged files, with 40 changes each |
| `every_distribution_is_valid` | All small lists of cells |

At the end of each random run, all rows are deleted. Then every page except the roots must be in the freelist. A single page that a merge forgot would fail the test. A failing test prints its seed, so you can repeat it.

**Planted bugs.** The list now has 171 bugs, and the tests notice all of them. In the first run for this step, 12 of them survived, and most of these were missing checks for damaged files. The test with 3,000 damaged files did not notice, because a file with one missing check usually fails a moment later at another one. The new test `damaged_trees_are_errors` builds one damaged tree for each check by hand, and compares the message. One survivor was different. It showed that a check could never be true, so I deleted the check.

**An independent review.** A second reader made hundreds of databases with sizes exactly at the limits, and about 250,000 damaged files. The balancing had no bug, but three promises were not kept:

- **A tree could become too deep.** An insert into a tree with 20 levels worked and made it 21 levels deep. liteRust and SQLite both refuse to read more than 20 levels, so the whole table was lost. Now the insert fails, and the table stays readable. Only a very unusual file gets that deep.
- **A record that is too long gave an error without a rollback.** The check was outside of the closure.
- **A panic with a damaged freelist.** If the list contains the leaf that is being changed, an overflow page can overwrite it in the middle of an insert. `insert_cell` now checks the space again.

## Compare with Turso

These names are in [`btree.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/storage/btree.rs):

- **`balance`** is our loop in `store`. It decides between the root, the shortcut, and the general case.
- **`balance_non_root`** is `share_cells` and `distribute` together. It has more than 1,000 lines. It writes the pages in an order that never destroys a cell that is still needed, because it moves cells directly from page to page. We copy the cells first, which is slower but much shorter.
- **`balance_root`** makes the tree one level deeper.
- **`balance_quick`** is the shortcut for appends.
- **`MAX_SIBLING_PAGES_TO_BALANCE`** is 3, the same as our `SIBLINGS`.
- **`defragment_page`** and **`allocate_cell_space`** work with free blocks and fragments, which we never create.
- **`overflow_cells`** on a page holds the cells that do not fit, as in SQLite.

Look at the number of states in `balance`. Each of them is a point where the function can wait for the disk and continue later. Our version waits inside `read_page`, so it can keep everything in local variables. Step 11 is about this difference.

## Exercises

1. In the output of the example, `insert 13` makes pages with 4, 4, 3, and 2 rows. Follow the two passes of `distribute` and explain these numbers.

	<details><summary>Answer</summary>

	The three pages have 4, 4, and 5 rows, so there are 13. The first pass fills from the left: 4, 4, 4, 1. The second pass starts at the right. It moves one row from the third page to the last one, which gives 3 and 2. One more would make the right page larger, so it stops. The next pair is 4 and 3. After a move it would be 3 and 4, so nothing moves. The first two pages are both full.

	</details>

2. The deletes go down from 15 and skip 12, 8, and 4. Page 5 has the rows 9, 10, and 11 before `delete 11`. Why is it merged at `delete 10`, and not one delete earlier?

	<details><summary>Answer</summary>

	One row uses 117 bytes with its pointer, and a leaf of 512 bytes has space for 504. One third of that is 168. After `delete 11`, two rows use 234 bytes, which is enough. After `delete 10`, one row uses 117 bytes, so the page shares its cells with its neighbours.

	</details>

3. An interior page with seven cells of equal size must be split into two pages. How many cells does each page get?

	<details><summary>Answer</summary>

	Three and three. The cell in the middle moves up to the parent. If these were leaves, they would get four and three, and the parent would get a copy of a rowid.

	</details>

4. In `balance.rs`, set `SIBLINGS` to 2 and run the example again. Then try 5. What changes?

	<details><summary>Answer</summary>

	With 2, the leaves are 76% full after ascending inserts, and 85% after random ones. With 5, they are 98% and 93% full, but the example is much slower, because each balance moves more cells. Descending order stays at 51%. Three is a compromise between space and time.

	</details>

5. Why does `delete` not check whether the deleted rowid is also a key in an interior page?

	<details><summary>Answer</summary>

	A key is only a border: nothing larger is in the left child. This stays true when the row is gone. In an index tree, the interior pages hold real entries, so a delete there must find another entry to take the empty place. Step 9 needs that.

	</details>

6. A table has 1,000 rows of 3,000 bytes, with pages of 4,096 bytes. You shorten each row to 100 bytes with `insert`. What happens to the pages?

	<details><summary>Answer</summary>

	At first, each leaf has one row and is about three quarters full. A row of 100 bytes uses much less than one third of a page, so each replacement starts a balance. The short rows move together, and the old leaves go to the freelist. The file keeps its size, because free pages stay in it. SQLite does this only for deletes. When it replaces a row, it balances a page only if it is too full.

	</details>

## Read more

- [B-tree pages](https://www.sqlite.org/fileformat2.html#b_tree_pages), section 1.6 of the file format, with free blocks and fragments
- [The Ubiquitous B-Tree](https://dl.acm.org/doi/10.1145/356770.356776), the classic overview by Douglas Comer from 1979
- [SQLite's integrity check](https://www.sqlite.org/pragma.html#pragma_integrity_check), the judge of this step
