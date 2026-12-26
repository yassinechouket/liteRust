# Lesson 11. Async I/O and simulation

After this lesson, you can explain how one thread runs many queries at the same time, what a function must remember when it waits, and how a test finds a bug that only one of many orders of events shows.

A table scan in liteRust can now say "the page is not here yet" and give the thread back. And there is a new disk for tests. It decides when each page arrives, without threads and without a real clock, so the same seed always gives the same run.

| File | Job |
|------|-----|
| [`src/io.rs`](../../src/io.rs) | What a disk must offer: `File::start_read`, `Disk::wait`, and the `Completion` between them |
| [`src/io/simulated.rs`](../../src/io/simulated.rs) | The simulated disk: a clock that is a number, and a queue of events |
| [`src/pager.rs`](../../src/pager.rs) | `poll_page`: one read for everybody who wants the same page |
| [`src/btree.rs`](../../src/btree.rs) | Two state machines: a cursor that can stop between two pages, and a long record that arrives in parts |
| [`src/vdbe.rs`](../../src/vdbe.rs) | `Rows::poll_next`, and instructions that run again after a wait |
| [`examples/scans.rs`](../../examples/scans.rs) | Three queries on one thread |

## Try it first

The example runs three queries on one thread. Each one counts the rows of a small table on a slow, simulated disk:

```console
cargo run --example scans
```

```text
Seed 1. Each query counts the rows of a table with 150 rows.

   time   page   rows that each query has seen: ants, bees, cats
  822 µs      1        0      0      0
  872 µs     24        0      0      0
  924 µs     25        0      0     17
  932 µs     13        0      0     17
  936 µs      2        0      0     17
 1011 µs     26        0      0     33
 1041 µs      3       17      0     33
 1070 µs     14       17     17     33
...
At the same time:     1945 µs
One after the other:  4749 µs
```

Each line is a page that has arrived. The queries take turns, but nobody planned these turns. The page of `cats` came first, so `cats` could go on first.

Now try another seed, and then the same seed again:

```console
cargo run --example scans 7
cargo run --example scans 7
```

Seed 7 has another order than seed 1. But the two runs with seed 7 are equal, down to the last microsecond.

## The problem: a thread that waits

A fast SSD needs about 100 µs for one page. In this time, a processor core can execute some hundred thousand instructions. Until now, liteRust did nothing in this time. `read_at` gives the thread to the operating system, and gets it back with the bytes.

```text
one after the other     A: ■░░░░■░░░░■░░░░  B: ■░░░░■░░░░■░░░░      ■ work   ░ wait for the disk

at the same time        A: ■░░░░■░░░░■░░░░
                        B:  ■░░░░■░░░░■░░░░
```

There are two ways to use the time:

- **One thread for each query.** The operating system switches to another thread while one waits. This is easy to write. But each thread needs its own stack, and threads that share data need locks. The `Rc` and `RefCell` in our pager do not even compile with threads, so each thread needs its own connection with its own cache.
- **One thread that never waits for a single read.** The query tells the disk what it needs and gives the thread back. This is **asynchronous I/O**, or async I/O. The hard part moves into our code: a function must be able to stop in the middle.

Async I/O does not make the disk faster, and a single query still needs the same time. It only fills the gaps. So it helps when many things want to happen at the same time.

## Algorithm 1. A function that can stop

A normal function keeps its place on the stack: the loop variables, and the line that runs now. When it returns, the stack is gone. So a function that stops in the middle must keep its place somewhere else, in a struct. This is a **state machine**.

A scan of a B-tree has few states. `Position` in `src/btree.rs` has them in an enum:

```rust
enum Step {
	/// No move is under way.
	Rest,
	/// The scan starts, and it needs the root page.
	Root,
	/// The path is right, and the next row is the first one after it.
	Settle { previous: Option<i64> },
}
```

```text
          poll_first               root page is here            row found, or the end
  Rest ───────────────► Root ──────────────────────► Settle ──────────────────────────► Rest
    │                    ↺                             ↺  ▲
    │                  Pending                     Pending│
    └─────────────────────────────────────────────────────┘
          poll_advance: one position further
```

The answer of each call is a `Poll`, from the standard library:

```rust
enum Poll<T> {
	Ready(T),
	Pending,
}
```

`Pending` means: the page is on its way, call me again later. This word must go up through every layer, from the pager to the B-tree, to the machine, and to the caller. The macro `ready!` does this in the same way as `?` does it for errors:

```rust
let page = ready!(pager.poll_page(child))?;
```

If the page is not here, the function returns `Pending`. If the read has failed, it returns the error. Otherwise it goes on with the page.

### First wait, then change

The next call starts the function from its first line again. This makes one mistake very easy:

```rust
self.position += 1;                                  // wrong
let page = ready!(pager.poll_page(self.child()))?;
```

If the page is missing, the function stops after the first line. The second call adds 1 again, and the scan skips a page. If the page is in the cache, everything works. So this bug passes every test with a small database in memory, and then it loses rows in production.

There are two safe ways, and liteRust uses both:

| Way | Where |
|-----|-------|
| Change nothing before the wait. Then it does not matter how often the function starts | `settle` in the B-tree: it enters a child only when the page is here. The program counter of the machine: it moves only at the end of an instruction |
| Change something, and remember that you did | `poll_advance` moves the position by one, and at the same time it changes `step` from `Rest` to `Settle`. The second call sees `Settle` and does not move again |

The first way is simpler, so take it when you can. The machine shows how far it goes. An instruction that has to wait runs again from its start, and the state of the whole program is still only one number.

### Correct is not enough

A function that starts again must also keep what it already has. A row with a text of 100 KB is on many overflow pages, and each page has the number of the next one. If the function forgets its parts after each wait, it still finds the right row, as long as the cache can hold all these pages.

With a smaller cache, it never ends. It reads page 1 and waits for page 2, and page 2 pushes page 1 out of the cache. Then it starts again, and needs page 1. So `LongRecord` keeps the bytes that it has, and the number of the next page.

## Algorithm 2. One read for many readers

`poll_page` in the pager looks in three places:

```text
poll_page(7) ──► in the cache? ───── yes ──► Ready(page)
                      │ no
                      ▼
                 on its way? ─────── yes ──► has it arrived? ── yes ──► into the cache, Ready(page)
                      │ no                         │ no
                      ▼                            ▼
                 start a read ───────────────►  Pending
```

The second place is a map from the page number to the running read. If five queries scan the same table, they want the same page at almost the same time. The first one starts the read, and the others find it in the map. So five scans of one table need as many reads as one.

### Who owns the bytes?

The disk needs a place for the bytes. The obvious idea is a buffer of the query, as in `read_at(offset, &mut bytes)`. But a query can go away while the disk is still working, for example because the caller has enough rows. Then the disk would write into memory that now belongs to somebody else. In C, this is a famous kind of bug. In Rust, the borrow checker rejects it, because `&mut bytes` would have to live until the end of the read.

So the bytes belong to the read. A `Completion` is a small shared box:

```text
   query ──► pager ──► Completion ◄── disk
                       [ empty ]           the read is running
                       [ bytes ]           finished
```

The pager has one clone, and the disk has the other. If the query goes away, nothing bad happens. The bytes arrive, and nobody asks for them.

### An old read must not come back

A running read belongs to a snapshot. Suppose that a query starts to read page 7 and then goes away. Another connection changes page 7 and commits. If a new query found the old read in the map, it would see the page from before the commit, next to other pages from after it.

So the map has a simple rule: when the last reader gives back the lock, the pager forgets all running reads. The test `an_old_read_does_not_come_back_later` plays this story.

### Do not sleep through the bell

The caller goes to sleep in `Database::wait` when all queries have returned `Pending`. What if the page of one of them has already arrived?

```text
query A   poll ──► Pending, page 7 is on its way
query B   a search by id. It blocks, so it calls wait() itself
             wait() ──► page 7 has arrived        nobody tells A
             wait() ──► page 12 has arrived       B goes on
caller    wait() ──► no read is running any more. Wait for what?
```

This is a **lost wake-up**, one of the oldest bugs in concurrent programs. Here it does not even need threads. My first version had it. `wait` always waited for one more event, and in this story it returned the error "no read is running".

The solution is to look at the state and not at the event. `Pager::wait` first checks whether any page is still on its way. If not, it returns at once, and the caller asks all queries again. If another page is still on its way, `wait` waits for this one, and A goes on after that. So A can lose the time of one read, but it can never sleep forever.

Why not return at once as soon as one page has arrived? Because maybe nobody wants this page any more. The query that asked for it can be gone, and nobody takes the page out of the map. Then `wait` would always return at once, and the program would run in a circle without ever waiting.

An error needs a clear way too. If the disk itself fails during `wait`, the pager gives the error to all running reads. So a query finds it in the usual way, with its next `poll`, and every state machine has only one way to its end.

## Algorithm 3. A clock that is only a number

How do you test code whose result depends on the order of events? With a real disk, each run has another order, and a bug appears once in a thousand runs. Then you start the program again, and the bug is gone.

`SimulatedDisk` removes all of this. It works like a computer game that is paused between two events. This is called a **discrete-event simulation**:

```text
clock: 924 µs        queue:   932 µs  page 13
                              936 µs  page 2
                             1011 µs  page 26

wait()  ──►  takes the first event, sets the clock to 932 µs, and delivers page 13
```

1. `start_read` chooses a random time between 50 and 150 µs. It puts the read into a queue that is sorted by the end of each read.
2. `wait` takes the first read out of the queue. It moves the clock to this time, reads the bytes, and puts them into the `Completion`.

Nothing really waits. The clock jumps. So a simulation with thousands of slow reads is finished in a moment, and the times in the output are still exact.

The queue is a `BTreeMap` with the key `(time, number of the read)`. The first lab shows the same algorithm in Python, with a heap:

```console
python labs/lesson11_scans.py
```

```text
time in microseconds for tables with 20 pages
scans   one after the other   at the same time   with generators
    1                  2033               2033              2033
    2                  3980               2122              2122
    4                  8208               2209              2209
    8                 16710               2250              2250
   16                 32191               2186              2186
```

With one scan, there is no difference. With 16 scans, the work takes as long as the slowest single scan. The last column is a surprise that you find in the section about Rust ideas.

### Everything that is left to chance

The same seed gives the same run only if there is no other source of chance. This is the list for liteRust, and it is short because of early decisions:

| Source | What we do |
|--------|------------|
| How long a read takes, and which one fails | The generator of the simulated disk decides |
| The salt of a new log ([lesson 8](08-transactions-and-recovery.md)) | It came from the operating system. Now it comes from `Disk::random` |
| Random rowids ([lesson 7](07-change-data-with-sql.md)) | The same |
| The order of a `HashMap` | It is different in each run, also with the same data. We look up single entries, and never depend on the order |
| Threads | There are none |
| The real clock | Only the wait for a lock uses it. A simulation has to avoid this wait |

One forgotten source is enough to lose the whole advantage. So one test runs a simulation twice, and compares every event, every row, and every byte of the files.

The generator is SplitMix64. It has 64 bits of state, and six lines of code: add a constant, then mix the bits with shifts and multiplications. It is not good enough for passwords, but good enough for a test.

## Algorithm 4. Let the seeds search

Now a test can try many orders of events. One simulation needs a few milliseconds, and each seed is another story:

```text
for each seed:
	3 readers and 2 writers share one database file
	repeat: choose one of them, and let it do a small step
		reader: start a query, ask for the next rows, or give up in the middle
		writer: insert, change, delete, begin, commit, roll back, or move the log
		sometimes: let reads fail for a while
	compare every row with a model in memory
```

The model is a list of rows for each table. It is so simple that we can trust it. Each reader gets a copy of the model when its query starts, because a query must see the state from its start.

If a simulation fails, the test prints its seed:

```console
SEED=234 cargo test random_simulations
SIMULATIONS=10000 cargo test --release random_simulations
```

The first command repeats one simulation, as often as you want, also with a debugger. The second one looks for new failures. In PowerShell, write `$env:SEED=234; cargo test random_simulations`.

The second lab has the bug from above, a scan that moves before it waits:

```console
python labs/lesson11_seeds.py
```

```text
pages in memory   first seed that finds the bug
           100%   none of 1000
            99%   11
            95%   1
            50%   1

seed 1, with 95% of the pages in memory:
  page 0 is here
  page 1 is here
  page 2 is missing, wait
  page 3 is here
  page 4 is here
  page 5 is here
  rows:    Ada, Bob, Kim, Max, Zoe
  correct: Ada, Bob, Eve, Kim, Max, Zoe
  the second run is the same: True
```

If all pages are in memory, a thousand runs do not find the bug. If one page in a hundred is missing, the eleventh seed finds it, and shows it again whenever you want.

## What still waits

`Pending` must go up through every layer. So one function that can wait changes all functions above it. This problem has a name: functions have a **color**. One color can wait, the other cannot, and the first one can only be called by its own color.

This step gives the new color to one path, the scan of a table:

| Part of a query | Can give the thread back |
|-----------------|--------------------------|
| `Rewind` and `Next` on a table | Yes |
| `Column` in a long row | Yes |
| A search for one id, and everything with an index | No, it waits on the spot |
| A sort with a temporary file | No |
| `Database::query`, which reads the list of tables | No |
| Changes and commits | No |

The other parts still work on a slow disk, because of one small function:

```rust
fn wait_for<T>(&self, mut poll: impl FnMut() -> Poll<T>) -> T {
	loop {
		match poll() {
			Poll::Ready(result) => return result,
			Poll::Pending => self.wait(),
		}
	}
}
```

It turns a function that can wait into one that blocks. So every algorithm exists only once. The ordinary iterator of `Rows` is `poll_next` inside of `wait_for`, and so is `read_page`.

A query that never needs the disk has the opposite problem. It never returns `Pending`, so it never gives way, and all others have to wait for it. For example, `SELECT count(*)` over a large table in the cache runs to its end in one call. Real systems count the instructions, and give way after some thousand of them.

## Rust ideas in this step

**`Poll` and `ready!` are not only for `async`.** They are ordinary items in `std::task`. Turso has its own type for this, because its `IO` variant also carries the completion to wait for.

**The compiler can write the state machine.** That is what `async fn` does. It turns each `.await` into a state, and each local variable that is still needed into a field. The generator in the first lab is the same idea in Python, and this is why the last two columns are equal. We write the states by hand because you should see them once. There are also practical reasons. A cursor in the middle of an `async fn` borrows the pager all the time, but the machine wants to change the pager between two instructions. And you can print a hand-written state, and test it.

**Who calls again, and when?** A `Future` gets a `Waker`, and the disk uses it to say which task can go on. We do not have this. After each `Database::wait`, the caller asks all queries again, also the ones whose page is still missing. This is simple, and fine for ten queries. For ten thousand, it would be too much work.

**`Weak` for a file that may close.** A running read needs the file. With an `Rc`, the read would keep the file open, and with it the lock of a connection that is already gone. A `Weak` does not keep it open. At the end of the read, `upgrade` returns `None` if the file is closed, and the read ends without a result.

**Default methods keep old code alive.** The trait `File` got `start_read`, and `Disk` got `wait` and `random`. All three have a default. So the real disk, the memory disk, and the disks in the tests did not have to change. Their `start_read` does all of the work at once, and the answer of the first `poll` is always `Ready`.

## How this step is tested

**The goal of this step** is that many scans progress on one thread, and that one seed always gives the same order of events. The first three tests check this directly.

| Test | What it proves |
|------|----------------|
| `a_query_does_not_wait_for_the_disk` | The clock stands still while a query runs, and each page is read once, even if the cache has space for only one |
| `many_scans_progress_on_one_thread` | All scans are in the middle at the same time, and together they need much less time than one after the other |
| `one_seed_gives_one_order` | Two runs have the same events and rows, and another seed has others |
| `random_simulations_find_no_wrong_row` | The simulation with readers, writers, and errors |
| `scans_of_the_same_table_share_their_reads` | Five scans read each page once |
| `queries_that_block_do_not_disturb_the_others` | The lost wake-up, with 20 seeds, and also with two connections |
| `a_page_that_nobody_wants_does_not_disturb_the_others` | A query goes away, and `wait` still waits for the next page |
| `a_long_row_does_not_start_again_after_each_wait` | A row on 200 pages, with a small cache. The thread is free during each read |
| `an_old_read_does_not_come_back_later` | The story with the commit between two queries |
| `a_failed_read_ends_only_one_query` | Another query that wants the same page tries again |
| `a_cursor_can_be_used_again_after_a_failed_read` | An error leaves no half-finished move behind |
| `a_file_that_shrinks_during_a_scan_is_damaged` | The end of the file inside a page is damage, not an error of the disk |
| `everything_else_also_works_on_a_slow_disk` | Joins, sorts, indexes, and changes give the same results as without the simulation |
| `a_lost_read_is_an_error` | If a disk forgets a read, the query ends with an error and does not wait forever |
| `waiting_for_nothing_does_not_take_forever` | A caller who waits without a reason gets the thread back at once |
| `a_seed_also_decides_about_random_numbers_in_the_files` | The salt of the log, and random rowids |
| `reads_that_end_at_the_same_time_both_end` | The number in the key of the queue |
| `a_slow_disk_only_changes_the_reads` | Writes, sizes, and syncs go to the other disk in the same order |
| `a_closed_file_gives_its_lock_back_before_its_reads_end` | The `Weak` in the running read |

**What the simulation found.** I ran 2,500 seeds in an optimized build, with 13,627 finished queries. No row was wrong. The seeds only found mistakes in my model. For example, seed 27 showed that a writer keeps its lock if a statement fails inside of a transaction. Seed 234 showed that the last connection empties the log only if it has committed something itself. Both are correct, and I had not thought of them. This is typical: a simulation also tests how well you know your own program.

**The older tests, on a slow disk.** In a copy of the project, I put a simulated disk under every pager of the 199 older tests. All of them passed. So the blocking functions give the same results, no matter how late a page arrives.

**Planted bugs.** I put 44 small mistakes into the code, one at a time. The tests missed 11 of them at first. The most interesting one was a scan that starts again from the root after each wait. It found the right rows, because the cache still had all pages from before. Only a cache with space for one page shows the difference. In the changed code after the review, I planted 11 more, and the tests missed one. Now they notice all 55 except one: `reset` also puts the state of the cursor back to `Rest`, and since the review, it always is `Rest` at this point. Several of the mistakes make the program run forever, so the test never ends.

**An independent review.** A second reviewer ran about 6,900 random queries on slow disks and compared them with SQLite, and also opened 900 damaged files. They found no wrong row, but these problems, which are fixed now:

- **The lost wake-up.** The example in the documentation of `poll_next` failed for 100 of 100 seeds if one of its two queries was a search by id. My tests had only used scans together.
- **My tests were too friendly.** The simulation allowed every I/O error, also in runs in which the disk never fails. The reviewer let the pager invent an error at every 40th read, and the test did not notice it. Now an error is allowed only if the disk has made one.
- **An error could leave a move half finished.** After a failed `first`, the cursor stood on no row, but `advance` went to row 1. One line had prevented this. When my tests passed without this line, I thought that nobody needs it, and removed it. It was the other way around: a test was missing.
- **The log was always empty when two runs were compared.** The last checkpoint had already moved its pages. So a random salt from the wrong place stayed hidden.

## How fast is it?

The [benchmark of step 11](../benchmarks/step-11-async-io.md) has all numbers. The short version, for 16 scans of 4 MB each:

| Pages come from | One after the other | At the same time, one thread | One thread for each |
|---|---|---|---|
| The SSD | 1180 ms | 227 ms | 232 ms |
| The memory of the operating system | 127 ms | 83 ms | 40 ms |

**Async I/O helps against waiting, and only against waiting.** With pages from the SSD, 16 scans on one thread are five times as fast as before. Then the SSD is the limit: a small program that only reads the same pages, without a database, needs just as long.

**If the pages are in memory, more cores are better.** Then there is almost nothing to wait for. One thread can use only one core, no matter how cleverly it takes turns.

**One query alone does not get faster.** It waits for one page after the other, as before. Exercise 3 changes this.

**Ordinary queries did not get slower.** Each row of a scan now goes through a `Poll` and a state machine. The compiler turns this into a few comparisons. In a direct comparison with step 10, seven different tasks need between 4% less and 5% more time, and this is less than the difference between two runs of the same program.

## What is missing

- **A real asynchronous disk.** The disk of the operating system still reads at once, and the benchmark uses threads as a replacement. Linux has io_uring for this, and Windows has IOCP. Both need `unsafe` code or a dependency.
- **Asynchronous searches, sorts, and commits.** They wait on the spot, see [above](#what-still-waits).
- **Asynchronous writes.** A commit waits for `sync`, which often needs more time than a read. In this time, other queries could work.
- **Read-ahead.** A scan knows its next pages from the page above them, and could ask for many at once. Exercise 3 does it for one page.
- **A break for queries that never wait.**
- **Simulated crashes together with simulated reads.** [Lesson 8](08-transactions-and-recovery.md) tests crashes, and this lesson tests slow reads, but no test mixes them.

## Compare with Turso

- **[`IOResult` and `return_if_io!`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/types.rs)** are our `Poll` and `ready!`. Every function that may need a page returns an `IOResult`. In `core/storage/btree.rs`, each larger operation has its own enum of states, such as `CursorSeekState`, `BalanceSubState`, and `DestroyState`.
- **The `IO` trait** in [`core/io/mod.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/io/mod.rs) is our `Disk`. Its `step` is our `wait`. There are versions for io_uring, for ordinary Unix systems, for Windows, and for the memory.
- **The rule "first wait, then change"** is also in the [notes for people and agents](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/.claude/skills/async-io-model/SKILL.md) who work on Turso.
- **[`memory_yield.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/io/memory_yield.rs)** is a disk in memory that never answers at once. Every operation needs a `step`, so every test also tests the way back into a function.
- **[`testing/simulator`](https://github.com/tursodatabase/turso/tree/8f48234efdc304a38ef53735082b6666cbe9221c/testing/simulator)** creates random SQL, runs it on a disk with random delays and errors, and prints the seed of a failure. It can also make a failure smaller, until only a few statements are left. [`testing/concurrent-simulator`](https://github.com/tursodatabase/turso/tree/8f48234efdc304a38ef53735082b6666cbe9221c/testing/concurrent-simulator) does this with many connections.

## Exercises

1. The scan in `labs/lesson11_seeds.py` moves before it waits. Change one line, so that it finds all rows for every seed. Which of the two safe ways is it?

	<details><summary>Answer</summary>

	Read first, and move after that:

	```python
	row = disk.poll_page(self.page + 1)
	if row is None:
	    return "wait"
	self.page += 1
	return row
	```

	This is the first way: change nothing before the wait. All percentages then show `none of 1000`.

	</details>

2. The queue of the simulated disk has the key `(time, number)`. What goes wrong if the key is only the time?

	<details><summary>Answer</summary>

	Two reads can end at the same nanosecond. In a map, the second one would replace the first one. The first read then never ends, and its query could wait forever. In our case, the disk notices that its queue is empty, and the query ends with the error "no read is running". The number also decides which of the two comes first, so this does not depend on chance.

	</details>

3. Each scan asks for one page at a time. Let `settle` in `src/btree.rs` also ask for the child after the current one, just before `let page = ready!(pager.poll_page(child))?`. What changes in the example?

	<details><summary>Answer</summary>

	```rust
	if level.position + 1 < level.node.positions()
	    && let Some(neighbour) = level.node.child(level.position + 1)?
	{
	    let _ = pager.poll_page(neighbour);
	}
	```

	The time for one query after the other falls from 4749 to 3334 µs, and the time for all together from 1945 to 1442 µs. Now a single query also has two reads at the same time. This is read-ahead. The answer of `poll_page` does not matter, because the read stays in the map of the pager. But a query with `LIMIT 1` now reads a page that it does not need.

	</details>

4. Every page needs 100 µs on the disk and 5 µs of work. The disk can do any number of reads at the same time. How long do 16 scans of 1,000 pages need, one after the other and at the same time? How many scans make sense?

	<details><summary>Answer</summary>

	One after the other: 16 × 1,000 × 105 µs = 1.68 s. At the same time: a page needs 105 µs, and in this time the thread has 80 µs of work for all 16 scans. This fits. So each round needs 105 µs, and everything needs about 0.105 s.

	With 21 scans, the thread always has work. More scans make each round longer, so the time grows again. Then the processor is the limit and no longer the disk, and more threads would help.

	</details>

5. The simulated disk reads the bytes at the end of the time and not at the start. Which mistake does this help to find?

	<details><summary>Answer</summary>

	Somebody changes a page of the database file while another connection still reads it. For example, a checkpoint that does not wait for the readers. If the simulation took the bytes at the start, the read would always see the old version, and the mistake would stay hidden. A real disk promises neither the start nor the end, and could even mix both.

	</details>

6. Why is `SEED=5` not enough to repeat a failure from last month?

	<details><summary>Answer</summary>

	The seed only chooses the random numbers. The program turns them into statements and reads. If the code or the test has changed since then, the same numbers can tell another story. So write down the version of the code together with the seed, or turn the failure into a normal test with fixed steps.

	</details>

## Read more

- [Serverless Runtime / Database Co-Design With Asynchronous I/O](https://penberg.org/papers/penberg-edgesys24.pdf), the paper behind the design of Turso
- [What color is your function?](https://journal.stuffwithstuff.com/2015/02/01/what-color-is-your-function/) by Bob Nystrom
- [Asynchronous Programming in Rust](https://rust-lang.github.io/async-book/), about `Future`, `Poll`, and `Waker`
- [Simulation and testing in FoundationDB](https://apple.github.io/foundationdb/testing.html), the database that made this way of testing famous
- [Efficient IO with io_uring](https://kernel.dk/io_uring.pdf), about the queues between a program and Linux
