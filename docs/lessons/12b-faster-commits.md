# Lesson 12b. Faster commits

After this lesson, you can keep a file open that another program may delete, and still never write into the wrong file.

This is an extra step after the end of the plan. The [benchmark of step 12](../benchmarks/step-12-concurrent-writers.md) showed that liteRust with one writer makes only half as many commits per second as SQLite. A user sees nothing new here, except that it is faster.

| File | Job |
|------|-----|
| [`src/pager/transaction.rs`](../../src/pager/transaction.rs) | `look_at_log` decides whether the open log is still the right one |
| [`src/pager/wal.rs`](../../src/pager/wal.rs) | `Wal` keeps the file, and writes the next commit into it |
| [`src/io.rs`](../../src/io.rs) | A file in memory can now be deleted while it is open, as on a real disk |
| [`tests/integration/log.rs`](../../tests/integration/log.rs) | Deletes, empties, and replaces the log between two commits |
| [`labs/lesson12b_counter.py`](../../labs/lesson12b_counter.py) | Shows when SQLite may delete the log |

## The result

| | Step 12 | Step 12b | SQLite |
|---|---|---|---|
| Commits per second with one writer | 369 | 574 | 720 |
| Read one row | 158 µs | 75 µs | not measured here |

The [benchmark page](../benchmarks/step-12b-faster-commits.md) has the ranges, and explains how I measured.

## Where the time goes

A commit has to wait for the disk, and nobody can make this faster. But liteRust needed twice as long as the disk. So I wrote a small program without a database. It appends to a file, waits for the disk, and measures each call:

| Call | Time |
|---|---|
| Append 8,240 bytes | 25 µs |
| Wait for the disk (`sync`) | 1,262 µs |
| Then open the same file by its name, and close it | 629 µs |
| Or only ask how large the file with this name is | 507 µs |
| Open it a second time, and close it | 100 µs |
| Open another file that has not changed, and close it | 169 µs |
| Look for a file that does not exist | 42 µs |
| Read 32 bytes from the file that is already open | 14 µs |

The third and the fourth line are the surprise. On this Windows computer, it takes 0.5 to 0.6 ms to look for the log by its name if the log has just changed. It does not matter whether we open the file, or only ask how large it is. A file that has not changed is much cheaper, and so is a second look. I did not find out who needs this time. A virus scanner that looks at each changed file would explain it.

A commit always changes the log. So the next transaction always pays the high price, and liteRust looked for the log three times in each transaction:

1. At the start, to find new commits.
2. Before the first change, to check that nobody was faster.
3. At the commit, to write the new frames.

**The file that is already open costs almost nothing.** We can read its header in 14 µs. So the goal is clear: open the log once, and keep it.

## The trap

Lesson 9b had the same idea, and I did not dare to do it. Look at what can happen:

```text
liteRust  commits. The log is open, and stays open
SQLite    opens the database, reads, and closes it again.
          It was the last one, so it copies the log into the database, and deletes the log
liteRust  commits again, into the file that it has open
```

The last commit works without any error. A deleted file stays usable for everybody who has it open, and disappears when the last one closes it. We used this for temporary files in [lesson 10](10-sort-group-and-join.md). But here it means that liteRust writes a commit into a file that nobody can ever find again. It says "saved", and the change is lost.

SQLite does not have this problem. Each connection keeps a shared lock on the database file as long as it is open, and only somebody with an exclusive lock may delete the log. We cannot do the same, because our checkpoint needs an exclusive lock too. With two open connections, there would never be a checkpoint again.

So we need a cheap way to notice that the log is gone. My first ideas all failed:

| Idea | Why not |
|---|---|
| Ask whether the name still belongs to the same file | This looks for the file by its name, and costs the same 0.5 to 0.6 ms |
| Compare the creation time | Windows gives a new file the creation time of a deleted one with the same name. I tried it, and both times were equal |
| Forbid others to delete the file | Only Windows can do this. SQLite then goes on without an error, but nobody cleans up any more. Even `PRAGMA journal_mode = DELETE` leaves a log behind |

## Ask another question

The question "is this still the same file?" is expensive. But there is another question, and its answer is enough: **can anybody have deleted the log?**

SQLite deletes a log only when nobody needs it any more. This is the case when all its pages are in the database file. And there is a number that shows this: the **change counter**, 4 bytes at position 24 of page 1. We know it from [lesson 1](01-bytes-on-disk.md), and each commit of liteRust adds 1 to it.

The new page 1 goes into the log, like all other pages. So the counter in the database file stays old until a checkpoint copies page 1:

| | Counter in the database | Counter in the log |
|---|---|---|
| After a checkpoint | 7 | - |
| We commit | 7 | 8 |
| We commit again | 7 | 9 |
| Somebody makes a checkpoint | 9 | 9 |

This gives a simple rule:

> If the counter in the database file is older than the one that we know from the log, the log is still needed. So nobody has deleted it.

We have the database file open anyway, so this costs one short read.

The lab shows both counters while real SQLite works with a database:

```console
python labs/lesson12b_counter.py
```

```text
                                  database   log   the log is
first: CREATE TABLE                      1     2   still needed
second: CREATE TABLE                     1     3   still needed
second: checkpoint                       3     3   can go at any time
first: CREATE TABLE                      3     4   still needed
second closes                            3     4   still needed
first closes                             4     -   deleted
third: SELECT                            4     -   empty
third closes                             4     -   deleted
```

Look at the third line. After the checkpoint, both counters are equal, but the log is still there. SQLite deletes it later, when it closes, and this does not change the database any more. So it would be wrong to ask "has the counter in the database changed since the last time?". The right question is whether it is older than ours.

**Why does the counter never go back?** SQLite takes the counter that it has read, and writes the next one. One connection can write the same number for many commits, because SQLite itself does not need the counter in this mode. But it never writes a smaller one. The counter has 32 bits, so after 4 billion changes, it starts again at 0. The code compares with `wrapping_sub`, which gives the distance between two counters, also across this border:

```rust
let missing = known.header.change_counter.wrapping_sub(saved.change_counter);
missing.cast_signed() > 0
```

## My rule was wrong

All tests passed with this rule, also a random one with real SQLite. Then an independent review found a way to lose a commit:

```text
SQLite A  has the database open, and does nothing
SQLite B  writes a commit into the log, and somebody kills it during the sync
liteRust  reads the log. The commit of B is complete there, so we know counter 9
SQLite A  closes. It was the last one, so it cleans up:
          it copies the log into the database, but without the commit of B. Then it deletes the log
liteRust  finds counter 8 in the database. This is older than 9, so "the log is still needed"
```

And the next commit goes into a deleted file.

How can A not know the commit of B? SQLite does not read the whole log each time. It keeps a list of the frames in the `-shm` file, which all connections of SQLite share. A commit gets into this list only after its `sync`, and B did not come so far. For A, these frames are the rest of a crash. For us, they are a commit, because we have only the log itself.

My mistake was one word in the sentence "SQLite deletes a log when all its pages are in the database". It should say: all pages **that SQLite knows**. So we need a second condition. When we read the log, SQLite must not have a list. Then the `-shm` file is empty or missing. Whoever opens the log later must read all of it to make a new list, and finds what we have found.

> If SQLite knows our newest commit or will find it, and the counter in the database file is older than ours, nobody has deleted the log.

This costs almost nothing. A writer must check anyway that `-shm` is empty. A reader has to look at it only when it finds new commits.

**If you copy a shortcut, copy the condition that makes it safe as well.** This was the last sentence about the journal in [lesson 9b](09b-make-it-faster.md#what-did-not-work), and here I needed it again. The condition is often invisible, because the original program always fulfills it.

## The algorithm

This happens at the start of each transaction, when we have the shared lock on the database file:

```rust
let mut can_keep_file = false;
if self.wal.is_known_to_all() && self.wal.frames() > 0 && self.is_database_older()? {
    let look = self.wal.look()?;
    if look.is_unchanged() {
        return Ok(look);
    }
    can_keep_file = look.is_continued();
}
if !can_keep_file {
    self.wal.set_file(self.disk.open(FileName::Log)?);
}
self.look_at_log_and_list()
```

There are three conditions. If one of them is not true, we look for the log by its name, as before. This is always correct, only slower.

1. **SQLite knows our frames, or will find them.**
2. **The database is older than what we know.**
3. **The log still starts with the frames that we know.** This one is about a rare case. We read a commit of another liteRust. Then its `sync` failed, and it cut the frames out of the log again, as in [lesson 8](08-transactions-and-recovery.md#when-a-commit-fails). Now the log can be empty although our counter is newer than the one in the database.

The check for `frames() > 0` only saves a read. SQLite deletes an empty log too, and does not change the database. But without frames, we know the counter from the database file itself, so the second condition is never true.

After this, the shared lock protects us. Nobody can make a checkpoint or delete the log until the transaction ends. So the second and the third look in the same transaction use the open file without another check.

## What stays as it was

**The `-journal` file.** We still look for it at the start of each transaction, although this costs about 0.05 ms. I tried to use the new rule for it too. A test failed, and it was right: I had made [the same mistake in lesson 9b](09b-make-it-faster.md#what-did-not-work). On Linux and macOS, SQLite does not see our locks, and can write a journal while our log is there. Now a comment in the code says this too.

**The `-shm` file.** A writer opens it for each transaction, and locks it. This costs almost 0.2 ms. But the lock is the only thing between two writers. If somebody deletes the file by hand after a crash, a writer with the old file and one with the new file would both think that they are alone. I did not want to save 0.2 ms at this price.

**Deleting files by hand.** The rule says what SQLite and liteRust do. It cannot see a person who deletes or replaces `file.db-wal` while a program has the database open. SQLite has [the same limit](https://www.sqlite.org/howtocorrupt.html#_unlinking_or_renaming_a_database_file_while_in_use).

## A shorter commit

There was another problem in the same story, and it is older than this step. This time, A does not close. It writes a shorter commit over the first frames of B:

```text
SQLite B  is killed. Its commit is in frames 5, 6, and 7, but not in the list of SQLite
liteRust  reads frames 1 to 7
SQLite A  writes a commit into frame 5
liteRust  looks at the last frame that it knows. Frame 7 is still the same, so "nothing has changed"
```

Usually, the last frame is enough, because its checksum covers everything before it. But it was calculated with the old frame 5.

So liteRust now remembers one of three things about its snapshot, and not only yes or no:

| `Known` | Meaning | What follows |
|---|---|---|
| `ToAll` | SQLite has no list, so it must read the whole log first | We can keep the log open |
| `Listed` | The last checksum in the list of SQLite is the end of our snapshot | The last frame is enough. SQLite can [start the log again](08-transactions-and-recovery.md#when-sqlite-starts-the-log-again), but only after it has copied all of our frames |
| `No` | We have read a commit that is perhaps not in the list | We read the whole log again at the next start |

**Look twice at the list.** `ToAll` needs an empty `-shm` file, but one look is not enough. The review of this change found a story with three programs. We read the log. SQLite writes a commit and closes. Another SQLite starts, empties `-shm` for its own new list, and is killed. Now we find an empty file, and believe that everybody will read what we have read, but the log has already changed. So the file must be empty before we read the log, and also after it. At the end, the header of the log must still be the same.

## How this step is tested

| Test | What it proves |
|------|----------------|
| `nobody_looks_again_for_a_log_that_is_still_needed` | Two writers and a reader work in turns, and nobody opens the log again. This test failed before the change |
| `a_commit_never_goes_into_a_deleted_log` | The trap from above |
| `a_commit_that_sqlite_did_not_finish_does_not_hide_a_deleted_log` | The first condition, with the story of the review |
| `a_log_can_disappear_long_after_its_checkpoint` | The second condition. Real SQLite copies the log, waits, and then deletes it |
| `an_empty_log_can_disappear_without_a_trace` | The same for an empty log, where nothing is copied |
| `a_commit_that_was_cut_out_does_not_hide_a_deleted_log` | The third condition |
| `the_first_commit_makes_the_name_of_the_log_safe` | On Unix, the name of a new file needs its own `sync` |
| `both_engines_can_take_turns_in_the_same_files` | Three connections of liteRust and one of SQLite do 720 random things to real files. SQLite commits, cleans up, changes its journal mode, gets killed, and makes four kinds of checkpoints |

**A random test finds only what it can do.** The last test ran 720 steps and missed the case of the review, because its SQLite never got killed. I added this, and the test still passed: the killed SQLite inserted a row, and that does not change page 1. Only when it also creates a table does the counter move. Then the old code failed after 5 steps.

**The disk in memory was too friendly.** It found a file by its name at each read. So an open file could never be a deleted one, and no test in memory could fall into the trap. Now `MemoryDisk` hands out the file itself, and `remove` takes only its name away. If a test uses a model of something real, ask what the model cannot do.

**Planted bugs.** I put 15 small mistakes into the new code, one at a time. The first tests missed four of them. Two led to better tests: the story of the cut commit was told in a way that could not fail, and nobody checked the name of the log. The other two were no mistakes. The code worked just as well without these lines, so I removed them.

**An independent review** found the killed commit, and proved it with a killed process. After the fix, I ran its random tests again: 5,000 runs with a disk that fails, half of them with a version store, and 40 runs with real files. No commit was lost.

## Compare with SQLite and Turso

- **SQLite** keeps a shared lock for the whole life of a connection, as described above. The checkpoint can work anyway, because other locks in the `-shm` file say which frames each reader still needs. In SQLite's source, `sqlite3WalClose` deletes the log, and `walFrames` shows the order of a commit: frames, `sync`, list.
- **Turso** opens the log once, and all connections of a process share it. According to its [manual](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/docs/manual.md), a database belongs to one process, except in an experimental mode. So nobody else can delete the log.

## Exercises

1. Why is it not enough to compare the length of the open log with the length that we know?

	<details><summary>Answer</summary>

	A deleted file keeps its length. Everything in it looks as it did before, and only its name is gone. The open file itself cannot tell us.

	</details>

2. A commit of liteRust always writes page 1, also if only page 5 has changed. What would go wrong with the rule if it did not?

	<details><summary>Answer</summary>

	The counter in the log would not grow. Both counters would be equal, so the second condition would be false, and we would open the log each time. This is slow, but it is not wrong. The rule only says "keep the file" when it has a proof.

	</details>

3. In `is_database_older`, replace `> 0` with `!= 0`. Which test fails, and what is the story behind it?

	<details><summary>Answer</summary>

	`both_engines_can_take_turns_in_the_same_files` fails. SQLite copies our commits into the database, makes some more, and deletes the log. Now the counter in the database is not equal to ours, because it is newer.

	</details>

4. Run the lab, and look at the lines of the first and the second connection. Then let `first` create two tables one after the other before `second` opens the database. Does the counter grow by 2?

	<details><summary>Answer</summary>

	No. After `CREATE TABLE t`, the counter in the log is 2, and it is still 2 after the next tables. SQLite adds 1 to the number that it has read from page 1, and does not read the page again while nobody else changes the database. When `second` makes a commit, it writes 3, and the next one of `first` is 4. For our rule, this is enough, because the number never gets smaller.

	</details>

## Read more

- [Write-ahead logging](https://www.sqlite.org/wal.html), and there "The WAL file", about the moment when SQLite deletes it
- [How to corrupt an SQLite database file](https://www.sqlite.org/howtocorrupt.html)
- [The change counter](https://www.sqlite.org/fileformat2.html#file_change_counter) in the file format of SQLite
