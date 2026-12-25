# Lesson 3. The pager

After this lesson, you can explain how a database keeps the right pages in memory, how it changes a file without rewriting it, and how it uses the space of deleted rows again.

Until now, liteRust only read files, and it read every page from the file each time. This step adds the layer that the rest of the project writes through.

| File | Job |
|------|-----|
| [`src/io.rs`](../../src/io.rs) | The `File` trait, with a disk version and a memory version |
| [`src/pager.rs`](../../src/pager.rs) | Creates a database, and reads, changes, and commits pages |
| [`src/pager/cache.rs`](../../src/pager/cache.rs) | Keeps pages in memory, and decides which page has to leave |
| [`src/pager/freelist.rs`](../../src/pager/freelist.rs) | Allocates and frees pages |
| [`examples/cache.rs`](../../examples/cache.rs) | Measures the cache |

**Warning:** a commit in this step is not safe against a crash. If the program or the power fails during a commit, the file can be damaged. Step 8 solves that problem. It moves the writes of a commit into a log, so the order of the writes in this lesson is no longer the one in the code.

## Try it first

Create a database with liteRust, and then use it with real SQLite, here from Python:

```console
cargo run -q -- create labs/first.db
python -c "import sqlite3; print(sqlite3.connect('labs/first.db').execute('PRAGMA integrity_check').fetchone())"
cargo run -q -- create labs/first.db
```

The first command prints `created a database with 1 page of 4096 bytes`. SQLite answers `('ok',)`. The last command fails, because `create` never overwrites a file.

Now measure the cache. The example makes 100,000 searches for random rowids in the database from lesson 2:

```console
python labs/lesson02_tree.py
cargo run --release --example cache
```

```text
cache pages   found in cache   read from file
          1               0%           300094
          4              36%           190871
         20              64%           106500
        100              67%            98999
        500              68%            93148
       2000              75%            72212
       8000              97%             7075
```

The example also prints the time, which depends on your computer. Look at the row for 20 pages. The tree has one root and 18 interior pages, so with 20 pages, nearly all of them stay in memory. Most searches then read only their leaf. That is about one read instead of three, with a cache of 80 KB for a file of 29 MB. After that, a larger cache helps only slowly, because random searches rarely need the same leaf twice.

## The problem

The B-tree wants to say "give me page 5372" and "change this byte on page 3". The pager makes that simple request work, and it has four questions to answer:

1. Memory is full. Which page has to leave?
2. A page was changed in memory. When does the file get the change?
3. Somebody still reads a page that somebody else wants to change. What happens?
4. The B-tree needs a new page. Where does it come from?

## Algorithm 1. SIEVE decides which page leaves

The best choice is the page that is not needed for the longest time. Nobody knows the future, so each rule guesses from the past:

| Rule | Who leaves | Weakness |
|------|------------|----------|
| FIFO | The page that came in first | The root of a tree leaves too, although every search needs it |
| LRU | The page that was not used for the longest time | One scan of a large table pushes out everything else. Each read must also reorder a list |
| SIEVE | The first page without a mark, in the direction of the hand | A long scan can still push out a popular page, if the hand arrives twice before its next use |

SIEVE is from 2024, and Turso builds on the same idea. The pages stand in a queue, in the order in which they came in. Each page has one bit, the mark. A hand moves from the oldest page to the newest one, and then starts again.

- **A page is used:** set its mark. The page does not move.
- **A page has to leave:** if the page at the hand has a mark, remove the mark and move the hand on. If it has no mark, evict it.
- **A page comes in:** add it at the new end, without a mark.

```text
oldest                          newest
  A*     B      C*     D      E              * = used since the hand was here
         ^ hand

page F comes in: B has no mark, so it leaves

  A*     C*     D      E      F
         ^ hand

page G comes in: C loses its mark, and D leaves

  A*     C      E      F      G
                ^ hand
```

A new page starts without a mark, so it must be used a second time before the hand arrives. The pages of a scan are used only once, so they leave soon. The popular pages stay at the old end of the queue.

The lab compares the three rules with a cache of 100 pages:

```console
python labs/lesson03_eviction.py
```

```text
searches only
  Fifo   87.6% of the pages were in the cache
  Lru    90.7% of the pages were in the cache
  Sieve  93.1% of the pages were in the cache
searches and scans
  Fifo   59.6% of the pages were in the cache
  Lru    59.9% of the pages were in the cache
  Sieve  65.3% of the pages were in the cache
```

This is one invented workload, so do not read it as a law. Change `searches` and `scans` in the lab, and see when the order changes.

**The cost.** To use a page is one hash lookup and one bit. To evict one, our code removes an entry from a `Vec`, which moves the entries after it. With the default of 500 pages, that is at most 2,000 bytes. A linked list avoids the move, but in Rust it needs `unsafe` or indices. The default limit is 2,000 KB of pages, as in SQLite.

## Algorithm 2. Changed pages wait for the commit

A page in memory that differs from the file is often called **dirty**. If the cache evicted such a page and forgot it, the change would be lost. If it wrote the page to the file early, the file would hold half of a transaction.

liteRust avoids both. A changed page moves out of the queue into a second collection:

```rust
unchanged: HashMap<PageNo, Entry>,     // may leave at any time
changed: BTreeMap<PageNo, Page>,       // stays until the commit
```

The hand never sees a changed page. There is no check that somebody can forget. The price is memory, because a transaction that changes 1 GB of pages needs 1 GB. SQLite and Turso can write changed pages early when memory gets low, and then they need a journal or a log to undo it.

`commit` does this, in this order:

1. Add 1 to the change counter in the header, so other programs know that their caches are old.
2. Store the number of pages and our version number in the header. Page 1 now counts as changed too.
3. Extend the file, if it has to grow.
4. Write the changed pages, sorted by page number.
5. Call `sync`, and only then treat the pages as unchanged.

The `BTreeMap` gives the sorted order for free. Neighbouring pages are written one after the other, which is the fastest pattern for a disk.

**Why `sync`?** A write gives the bytes to the operating system, which keeps them in memory for a while. `sync` waits until the disk has them. It is slow, so databases try to call it only once per commit.

**What if step 4 fails?** The disk can be full, for example. The pages still count as changed, so you can call `commit` again, and it writes everything again. Writing the same page twice does no harm.

## Algorithm 3. Copy on write

A cursor reads page 9 while somebody changes page 9. SQLite has rules about when that is allowed. We let the types decide:

```rust
pub type Page = Rc<[u8]>;
```

An `Rc` counts its owners. The cache is one owner, and each reader that holds the page is another one. `Rc::make_mut` returns bytes that you can change, and it looks at the counter first:

- The cache is the only owner: change the bytes in place.
- There are other owners: copy the page, and change the copy. The readers keep the old bytes.

So a page that you hold never changes under you, and a page is copied only when it is necessary. Step 12 uses the same idea on a larger scale: readers see an old version while a writer creates a new one.

## Algorithm 4. The list of free pages

When you delete a table, the file does not get smaller. Its pages go into the **freelist**, and the next insert uses them again. The lab shows this with real SQLite:

```console
python labs/lesson03_freelist.py
```

```text
8 large rows: 11 pages, 0 of them are free
table deleted: 11 pages, 9 of them are free
  trunk page 4, leaves [5, 6, 7, 8, 9, 10, 11, 3]
3 new rows: 11 pages, 6 of them are free
  trunk page 4, leaves [10, 6, 7, 8, 9]
```

Where do you store a list of free pages? In the free pages, because nobody else needs them. There are two kinds:

```text
header of page 1
  bytes 32 to 35: first trunk page
  bytes 36 to 39: number of free pages, trunks and leaves together
        |
        v
trunk page 4                                       next trunk page
+------------+-------+----+----+----+-----+       +------------+-----
| next trunk | count | 5  | 6  | 7  | ... |  ---> | next trunk | ...
+------------+-------+----+----+----+-----+       +------------+-----
   4 bytes    4 bytes   4 bytes for each leaf
```

- A **trunk page** holds the numbers of many free pages, and the number of the next trunk page.
- A **leaf page** of this list holds nothing. Its old bytes are still there, but they have no meaning.

A simple linked list, with one number on each free page, would also work. But then every page that you free must be written. With trunk pages, a freed leaf page is not written at all. To free 1,000 pages, you write one or two trunk pages.

To **free** a page, add it to the first trunk page. If that one is full, the freed page becomes the new first trunk page.

To **allocate** a page, take the last leaf of the first trunk page. If the trunk page has no leaves, take the trunk page itself. If the list is empty, the file grows by one page. The new page is always full of zeros in memory, so old bytes never appear again.

**A detail with a history.** A trunk page of 4,096 bytes has space for 1,022 leaves, but SQLite stops at 1,016. Versions before 3.6.0 had a bug and reported a full trunk page as corruption. The last six places stay empty, so that those old versions can still read new files. A file format keeps the bugs of its past.

### The page that nobody may use

SQLite locks a database by locking certain bytes of the file, which start at 1 GB (`0x4000_0000`). On Windows, a locked byte cannot be read or written by others. So the page that contains this byte must stay empty. `grow` skips it:

```rust
if number == self.lock_page() {
	number += 1;
}
```

If you forget this rule, all tests with small files pass, and the first database that grows past 1 GB is damaged.

## What the pager refuses

A program that changes a file must understand all of it. These databases can be read, but every change returns `Error::Unsupported`:

| Database | Why a change would be wrong |
|----------|-----------------------------|
| It uses a write-ahead log, or has a `-wal` or `-journal` file with data | Newer pages can be in the other file. Since step 8, we can read and write the log |
| It uses `auto_vacuum` | Special pages store the parent of each page, and we do not update them |
| A newer version of SQLite marks it as read-only for us | It can have rules that we do not know |

A damaged list of free pages is an error too. `allocate_page` checks each number that it takes from the file. Without the checks, a wrong number could give away page 1, and the next write would destroy the database.

## Rust ideas in this step

**A trait as a border.** `File` has five methods in this step, and the pager knows nothing else about the outside world. The tests use this. Their `TestFile` writes down each operation, and it can fail after any number of writes. You cannot ask a real disk to do that.

**`&self` to read, `&mut self` to change.** Many cursors can read at the same time, because `read_page` takes `&self`. `change_page` takes `&mut self`, so it does not compile while a cursor is open. "Many readers or one writer" is a famous rule for databases, and it is also the rule of the borrow checker.

**`RefCell` hides a change that the caller cannot see.** Reading a page changes the cache and the position in the file, but the result is the same. `RefCell` allows that behind `&self`, and it checks the borrows while the program runs. When we already have `&mut self`, `get_mut` skips this check.

**`Rc` and not `Arc`.** An `Arc` can move between threads and pays for it with atomic operations. The pager stays on one thread, so `Rc` is enough, and the compiler rejects the program if we forget that.

**`Box<dyn File>` and not a type parameter.** With `Pager<F: File>`, each type that contains a pager would need the parameter too. One indirect call costs almost nothing next to a read from a file.

## How this step is tested

| Test | What it proves |
|------|----------------|
| `sqlite_accepts_a_new_database` | SQLite accepts our new file with all eight page sizes, and can add a table to it |
| `a_written_header_has_the_same_bytes_as_in_sqlite` | Every header field that we write has the same bytes as in files from SQLite |
| `random_page_changes_survive_and_sqlite_agrees` | 20,000 random operations with a cache of only 3 pages lose nothing, and `integrity_check` finds no page that is lost or used twice |
| `trunk_pages_are_as_full_as_in_sqlite` | Our trunk pages have as many leaves as those of SQLite |
| `a_commit_writes_only_the_changed_pages` | Nothing is written before the commit, and then only the changed pages, in order. A page that was changed and then freed is not written |
| `a_failed_commit_can_be_repeated` | The commit is interrupted after each possible number of writes, and the second try gives the same file |
| `the_page_with_the_lock_byte_stays_empty` | The page at 1 GB is skipped. The test uses a file that only claims to be so large |
| `damaged_free_lists_are_errors` | Wrong numbers in the list give an error, and no panic |

The random test compares the pager with a **model**: a simple `BTreeMap` from page number to bytes. The model is too simple to be wrong, and any difference is a bug in the pager. The small cache is important. With a large one, no page would ever leave, and the test could not find a bug in the eviction.

Two more checks looked for mistakes in the tests and in the design.

**Planted bugs.** The list now has 126 bugs, and the tests notice all of them. 125 make a test fail. The last one never removes a mark, so the hand goes round forever and a test does not end. In the first run for this step, four survived. For example, a version of the cache that forgot all pages after a commit passed every test. The results were still correct, because the pager read the pages from the file again. It was only slow, and no test had looked at the number of reads.

**An independent review.** A second reader compared our cache with a small model of the published algorithm, and tried files that no test had used. It found these problems, which are now fixed and tested:

- **The hand got stuck.** When the newest page left, the hand waited at the end of the queue and did not start again at the oldest page. The next page came in exactly under the hand, so it was the next one to leave. In one test with 20,999 uses, the published algorithm found 20,399 pages in the cache, and ours found 499. Every result was still correct, so only a comparison of the hit rates could show it. The tests for the hand now contain this case.
- **`create` brought back an old database.** If the `-journal` or `-wal` file of a deleted database was still there, SQLite copied the old pages from it into our new database. `create` now refuses to work beside such a file.
- **One page was allocated twice.** In a damaged list, a trunk page can name itself as a leaf. SQLite reports that as corruption, and now we do too.

The first problem has a lesson of its own. A cache with a bug does not give wrong answers. It only gets slow, so you must measure it.

## Compare with Turso

These names are in [`page_cache.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/storage/page_cache.rs) and [`pager.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/storage/pager.rs):

- **`PageCache`** also has a queue and a `clock_hand`. Instead of one bit, each page has a counter up to `REF_MAX`, which is 3. A page that is used often survives more rounds of the hand. The queue is a linked list with raw pointers and `unsafe`, so an eviction does not move other entries.
- **`evictable`** decides whether a page may leave. A page that is dirty, locked, or in use must stay. In our cache, changed pages are in another collection, and `Rc` keeps a page alive for its readers even after it left the cache.
- **`check_spill`** starts to write changed pages into the log when the cache is 90% full. That is possible because Turso has a log.
- **`free_page`** fills a trunk page almost to the end. SQLite and liteRust stop six places earlier.
- **`allocate_page`** takes the first leaf of a trunk page and moves the others. We take the last one, so nothing has to move. SQLite can also search for a free page near a given page, which keeps the pages of one table together.
- **`pending_byte_page_id`** is the page with the lock byte.

## Exercises

1. A cache for 4 pages holds `A* B C* D`, from the oldest to the newest, and the hand is at A. Then this happens: E comes in, A is used, F comes in. Which pages leave, and what is in the cache at the end?

	<details><summary>Answer</summary>

	B and D leave. When E comes in, A loses its mark and B leaves, so the hand points to C. A is used and gets a mark again. When F comes in, C loses its mark and D leaves. The cache now holds `A* C E F`, and the hand is at E.

	</details>

2. The page size is 4,096. You free 10,000 pages, and the list was empty before. How many trunk pages does the list have?

	<details><summary>Answer</summary>

	Ten. A trunk page takes 1,016 leaves, and it is itself a free page. So each full trunk page covers 1,017 free pages, and 10,000 / 1,017 is a little less than 10.

	</details>

3. Which page has the lock byte when the page size is 4,096?

	<details><summary>Answer</summary>

	Page 262,145. The byte is at 1,073,741,824, and that divided by 4,096 is 262,144. Pages count from 1, so add 1.

	</details>

4. Look at the output of the freelist lab again. Which three pages did SQLite use for the new rows? Which ones would liteRust take?

	<details><summary>Answer</summary>

	SQLite used 3, 5, and 11, because these numbers are missing in the last list. liteRust always takes the last leaf, so it would take 3, then 11, then 10. Both are correct. The format says which pages are free, and not which one to use first.

	</details>

5. In `evict_one` in `cache.rs`, replace the condition `!mem::take(&mut entry.used)` with `true`. The compiler warns, but the program works. Which algorithm is this? Run the cache example again and compare the row for 20 pages.

	<details><summary>Answer</summary>

	It is FIFO, because the page at the hand always leaves, with or without a mark. With 20 pages, it reads 168,794 pages instead of 106,500. The root and the interior pages now leave again and again, although nearly every search needs them. With 8,000 pages, there is no difference, because the whole file fits.

	</details>

6. Why does `commit` call `sync` before it treats the pages as unchanged, and not after?

	<details><summary>Answer</summary>

	`sync` can fail. If the pages already counted as unchanged, a second `commit` would find nothing to write and report success. The changes would be lost without an error.

	</details>

## Read more

- [The freelist](https://www.sqlite.org/fileformat2.html#the_freelist), section 1.5 of the file format
- [The lock-byte page](https://www.sqlite.org/fileformat2.html#the_lock_byte_page), section 1.4
- [SIEVE is simpler than LRU](https://cachemon.github.io/SIEVE-website/), the website of the authors
- [How SQLite commits](https://www.sqlite.org/atomiccommit.html), which explains what our commit is still missing
