# Lesson 8. Transactions and recovery

After this lesson, you can explain how a database survives a power failure at any moment, and how one program can read while another one writes.

liteRust now has `BEGIN`, `COMMIT`, and `ROLLBACK`. Every commit goes through a write-ahead log, which is also called a WAL.

| File | Job |
|------|-----|
| [`src/format/wal.rs`](../../src/format/wal.rs) | The bytes of the log: header, frames, and checksums |
| [`src/pager/wal.rs`](../../src/pager/wal.rs) | Finds pages in the log, adds new ones, and recovers after a crash |
| [`src/pager/transaction.rs`](../../src/pager/transaction.rs) | Snapshots, locks, commit, rollback, and checkpoints |
| [`src/io.rs`](../../src/io.rs) | Now opens several files, and locks them |
| [`src/database.rs`](../../src/database.rs) | `BEGIN`, `COMMIT`, and `ROLLBACK` |
| [`tests/integration/transaction.rs`](../../tests/integration/transaction.rs) | Stops the disk after every write, and more |
| [`labs/lesson08_wal.py`](../../labs/lesson08_wal.py) | Recovers a log in 40 lines of Python |
| [`labs/lesson08_crash.py`](../../labs/lesson08_crash.py) | Repeats the crash from lesson 7, now with a log |
| [`labs/lesson08_restart.py`](../../labs/lesson08_restart.py) | Shows when SQLite writes over old frames |
| [`labs/lesson08_checksum.py`](../../labs/lesson08_checksum.py) | Changes a page without changing its checksum |

## Try it first

You need two terminals. Make a database, and open it in both:

```console
cargo build
cargo run -- create labs/bank.db
cargo run -- labs/bank.db
```

In the first terminal, start to move 70 from Ada to Linus:

```text
literust> CREATE TABLE accounts(name, money INT CHECK (money >= 0));
literust> INSERT INTO accounts VALUES ('Ada', 100), ('Linus', 20);
literust> BEGIN;
literust> UPDATE accounts SET money = money - 70 WHERE name = 'Ada';
```

Now 70 is missing. The second terminal must not see that, and it does not:

```text
literust> SELECT * FROM accounts;
Ada|100
Linus|20
literust> UPDATE accounts SET money = 0;
error: database is locked
```

Go on in the first terminal. The third statement fails, but only this one is undone:

```text
literust> UPDATE accounts SET money = money + 70 WHERE name = 'Linus';
literust> UPDATE accounts SET money = money - 70 WHERE name = 'Ada';
error: CHECK constraint failed: (money >= 0)
literust> SELECT * FROM accounts;
Ada|30
Linus|90
literust> COMMIT;
```

The second terminal now sees both changes together. Leave the shells open, and look at the log:

```console
cargo run -- log labs/bank.db
```

```text
page size       4096
salt            85 b2 58 49 71 90 16 6f

frame   page  transaction
    1      1
    2      2  commit, the database has 2 pages
    3      1
    4      2  commit, the database has 2 pages
    5      1
    6      2  commit, the database has 2 pages
```

There are three transactions: the `CREATE TABLE`, the `INSERT`, and yours. Your salt is different, because it is random. When you close both shells, the log is empty.

## The problem

Lesson 7 stopped a commit in the middle. Eight rows were gone, and no program could notice it. Three facts make this hard:

1. **A change needs several pages, but the disk writes them one at a time.** The power can fail in between.
2. **The disk can change the order.** Without a `sync`, the last write can be safe while the first one is lost.
3. **Even one page can be half written.** Many disks promise only that a sector of 512 bytes is complete. This is a **torn write**.

There is one thing that a disk does promise: after a successful `sync`, all earlier writes are safe. Everything in this lesson is built on that.

## Algorithm 1. Log first, database later

The rule has one sentence: **never overwrite the only copy of a page.**

A commit writes the new version of each page to the end of a second file, the log. The database file does not change. A copy of a page in the log is a **frame**. The last frame of a transaction has a mark, which is the commit.

```text
log:       | 1 | 2* | 3 | 1* | 2 |        * = a transaction ends here
frame:       1   2    3   4    5
```

A reader needs the newest version of a page, so it keeps an **index** in memory: page 1 is in frame 4, page 2 is in frame 2, page 3 is in frame 3. All other pages are in the database file. Frame 5 is not in the index, because its transaction has no end.

`commit` does this:

1. Update the header on page 1, so page 1 is part of every transaction.
2. Write one frame for each changed page, and mark the last one.
3. Call `sync`.

If the power fails before the end of step 3, the mark or something before it can be missing. Then the transaction never happened. After step 3, it is there forever. A transaction with 1,000 pages depends on one bit of information, and this is why it cannot be there in part.

The lab repeats the change that lost 8 rows in lesson 7:

```console
python labs/lesson08_crash.py
```

```text
UPDATE fruits SET name = name || ', very ripe' WHERE rowid < 15;
the database file is unchanged: True

the commit writes the log:
  stopped after the header: 40 rows, 0 of them ripe, check: ok
  stopped inside frame 1:  40 rows, 0 of them ripe, check: ok
  stopped after frame 1:   40 rows, 0 of them ripe, check: ok
  stopped inside frame 2:  40 rows, 0 of them ripe, check: ok
  stopped after frame 2:   40 rows, 0 of them ripe, check: ok
  stopped inside frame 3:  40 rows, 0 of them ripe, check: ok
  stopped after frame 3:   40 rows, 0 of them ripe, check: ok
  stopped inside frame 4:  40 rows, 0 of them ripe, check: ok
  stopped after frame 4:   40 rows, 14 of them ripe, check: ok

the checkpoint writes the database, and the log is still there:
  stopped after page 1: 40 rows, 14 of them ripe, check: ok
  stopped after page 2: 40 rows, 14 of them ripe, check: ok
  stopped after page 3: 40 rows, 14 of them ripe, check: ok
  stopped after page 4: 40 rows, 14 of them ripe, check: ok
the checkpoint is complete: 40 rows, 14 of them ripe, check: ok
```

The number of ripe fruits is 0 or 14, and never anything else. Real SQLite did every recovery here, so our log has the right format.

The log is also faster. A commit writes to one place, and usually waits for the disk only once. SQLite's older method, the rollback journal, copies the old pages to a second file first, and has to wait several times.

## Algorithm 2. A checksum over everything before it

How does a reader know that a frame is complete? The commit mark alone proves nothing, because the disk can write frame 4 before frame 2. Each frame has a header of 24 bytes in front of its page:

| Bytes | Field |
|-------|-------|
| 0 to 3 | The number of the page |
| 4 to 7 | The commit mark: the number of pages in the database, or 0 |
| 8 to 15 | The salt, a copy from the header of the log |
| 16 to 23 | The checksum |

The checksum is two sums, `a` and `b`:

```rust
a = a.wrapping_add(read([b0, b1, b2, b3])).wrapping_add(b);
b = b.wrapping_add(read([b4, b5, b6, b7])).wrapping_add(a);
```

A normal sum does not change if two numbers trade places. Here each sum contains the other one, so the order matters. But this is not a proof that nothing has changed, as [you will see](#when-sqlite-starts-the-log-again).

The important idea is the start value. **The checksum of a frame does not start at 0. It starts with the checksum of the frame before it.** So the checksum of frame 4 covers the header of the log and the frames 1 to 4. If frame 2 is missing, frame 4 is wrong too.

This makes recovery very simple:

1. Read the header of the log. If its checksum is wrong, the log is empty.
2. Read one frame after the other, and calculate the checksum.
3. Put the pages of each complete transaction into the index.
4. Stop at the first frame that is wrong. Forget the frames after the last commit mark.

There is no special program for a repair, and no flag that says "there was a crash". Every open does this. The second lab shows it with a log from SQLite:

```console
python labs/lesson08_wal.py
```

```text
the whole log:
  frame 1: page 2, commit with 2 pages
  frame 2: page 1
  frame 3: page 3, commit with 3 pages
  frame 4: page 2, commit with 3 pages
  forgotten: [], index: {1: 2, 2: 4, 3: 3}
  SQLite sees ['apple', 'banana']

one wrong bit in frame 3:
  frame 1: page 2, commit with 2 pages
  frame 2: page 1
  frame 3: not valid, so the log ends before it
  forgotten: [2], index: {2: 1}
  SQLite sees ['apple']

the last 100 bytes are missing:
  frame 1: page 2, commit with 2 pages
  frame 2: page 1
  frame 3: page 3, commit with 3 pages
  frame 4: cut
  forgotten: [], index: {1: 2, 2: 1, 3: 3}
  SQLite sees ['apple']
```

Look at the second part. Frame 4 is not damaged, but it is lost with frame 3. This is on purpose. The later transaction may depend on the earlier one, so the result must always be a state that existed at some time.

**What is the salt for?** SQLite does not delete the log after a checkpoint. It starts again at the beginning of the same file, and old frames stay behind the new ones. The salt is two random numbers in the header of the log and in each frame. A new start gets a new salt, so nobody takes an old frame for a new one.

The checksum finds accidents, and not attacks. Anybody can calculate it.

## Algorithm 3. Snapshots

The log has a second advantage. The old version of a page stays readable while a writer adds a new one. So a reader needs only one number, the end of the log when it started:

```text
log:       | 1 | 2* | 3 | 1* | 1 | 2* |
                  ^                  ^
                  reader A           reader B

reader A finds page 2 in frame 2, reader B finds it in frame 6
```

This is a **snapshot**. Reader A sees the same state until its transaction ends, no matter how many commits follow. Without `BEGIN`, each query has a snapshot of its own.

When a new transaction starts, the log can be longer, or a checkpoint can have emptied it. Reading everything again would be slow. liteRust compares two things: the header, and the checksum of the last frame that it knows. The checksum covers everything before it. If it is still the same, all known frames are still the same, and only the new ones must be read. The only exception is a commit of SQLite that [nobody has finished](#when-sqlite-starts-the-log-again). Then a shorter commit can replace the frames before the last one, so we read the whole log again.

### Who has to wait?

| | Lock on `bank.db` | Lock on `bank.db-shm` |
|---|---|---|
| Reader | Shared | |
| Writer | Shared | Exclusive |
| Writer that creates the first log | Exclusive, while it saves | Exclusive |
| Checkpoint | Exclusive | Exclusive |

Many can have a shared lock at the same time, but an exclusive lock allows nobody else. The table gives these rules:

- Readers and one writer never wait for each other. The writer only adds frames that no reader looks at.
- There is only one writer. A second one gets the error "database is locked".
- A checkpoint needs the database for itself, because it overwrites pages that a reader could need.
- The first commit to a database with a rollback journal needs it too. The next section explains why.

The operating system keeps the locks. When a program crashes, its locks are gone, so nobody has to clean up.

**A reader cannot always become a writer.** Imagine that two programs read "Ada has 100" at the same time. Both subtract 70, and both write 30. One of the two payments is lost. So liteRust compares the log again before the first change of a transaction. If somebody has committed since the snapshot, the change fails with "database is locked". You must end the transaction and start again, because your data is old. `BEGIN IMMEDIATE` avoids this. It takes the lock for writing first, and only then the snapshot.

### The first log

SQLite creates its databases in the older mode, with a rollback journal. The first commit by liteRust switches the database to the log. My first version did this with the locks of a normal writer, and it could lose a transaction of SQLite:

```text
SQLite    BEGIN, and reads. There is no log, so it uses only bank.db
liteRust  changes Ada, and commits. This creates the log
SQLite    changes Ben, and commits. It still knows no log, and writes into bank.db
everyone  reads the page from the log, where Ben has his old balance
```

SQLite reported success, but its change was gone, without any error. The reason is that SQLite looks for a log only when it starts to read. A connection that is already reading does not notice a new one.

So the first commit must wait until nobody is reading, and that is what an exclusive lock on the database means. SQLite takes the same lock when it switches the mode. If somebody is reading, the commit fails with "database is locked", and nothing has changed. After `BEGIN`, the transaction stays open, and you can try `COMMIT` again. Later commits do not need the lock, because then everybody knows the log.

**There is a gap between two locks.** Windows cannot turn a shared lock into an exclusive one. We must give the first one back and then ask for the second, and SQLite can commit between these two steps. Our pages would then be out of date. So after we have the lock, we read the header of the database file again. SQLite counts its commits there, in the change counter. If the header is different, if there is a journal of a crashed program, or if we get no lock at all, we undo the transaction and report an error.

An independent review of this change found two more cases:

- **A new database.** `Pager::create` checked that the file is empty, and then wrote the first page. SQLite could use the empty file in between. Now `create` also takes the exclusive lock first.
- **A log that is already there.** A crash can leave a log that has only its header. The database still says "rollback journal", but SQLite uses such a log. Nobody can miss it, so we do not need the lock, and we avoid the gap.

The reviewer also wrote a simulation, with two connections of liteRust and two of SQLite that do random things to one real database. I ran the old and the new code with the same random numbers, on Windows:

| Code | Random scripts | Scripts that lost a commit |
|---|---|---|
| Without the lock | 2,130 | 3 |
| With the lock | 1,986 | 0 |

The mistake is rare, and that is why the tests of this step did not find it at first.

You will meet this pattern in many programs: **whenever you give back a lock, everything that you checked under it can be wrong.** Check it again.

## Algorithm 4. The checkpoint

The log would grow forever. A **checkpoint** copies the newest version of each page into the database file, and empties the log:

1. `sync` the log.
2. Copy the pages into the database file.
3. `sync` the database file.
4. Cut the log to a length of 0.

Step 2 overwrites pages in the database, which was the great danger in lesson 7. Now it is safe, because the log still has all of them. After a crash, every page that is in the log is read from the log. So the half-written pages in the database are never used, and the next checkpoint writes them again.

The order is the whole algorithm. Each `sync` is there for one kind of crash:

**Why step 1?** Imagine that another program writes its frames, and somebody kills it before its `sync`. We can read these frames, because the operating system has them. But the disk may not have them yet. If we copied them and the power failed, some new pages could be in the database, while the log has lost the transaction. That is a state in between.

**Why step 3?** Otherwise the log could be gone before the pages are safe.

**Why no `sync` after step 4?** If the old log comes back after a crash, it does no harm. It has the same pages as the database.

But the next commit has to be careful. Imagine that the old log had 10 frames. The next commit writes a new header and 2 new frames, and the power fails. The disk may have saved the new frame 2, but neither the new length nor the new header. Then the file starts with the old header and the old frame 1. If frame 1 is a complete transaction, it is valid, and its page is older than the one in the database. The result is a mix of two states.

So the first commit in an empty log writes only the header, and calls `sync`. The frames follow after that. The new header has a new salt, so from this moment on, all old frames are useless. Before this moment, the old log is either complete or gone.

A checkpoint runs when a commit leaves 1,000 or more frames in the log, as in SQLite. It also runs when the last connection closes, and when you write `.checkpoint` in the shell. If somebody is reading, it does nothing, and the next commit tries again.

### When SQLite starts the log again

SQLite usually leaves out step 4. The log keeps its length, and the next writer starts again at its beginning. This lab uses real SQLite, and shows the fruit in each frame:

```console
python labs/lesson08_restart.py
```

```text
writer: apple                 apple
writer: banana                apple  banana
reader: BEGIN                 apple  banana
writer: checkpoint            apple  banana
writer: cherry                apple  banana  cherry
reader: COMMIT                apple  banana  cherry
writer: checkpoint            apple  banana  cherry
writer: date                  date  [banana]  [cherry]
writer: elderberry            date  elderberry  [cherry]
```

A fruit in brackets is in a frame of the old log, which has another salt. Look at `cherry`. All frames are already in the database, but the reader may still need frame 2, so SQLite adds a third one. After the `COMMIT` of the reader, nobody needs the old frames, and `date` goes over `apple`.

SQLite knows its readers, because each of them locks one byte of the `-shm` file. It does not know the readers of liteRust. The standard library of Rust can only lock a whole file, so we cannot take the same locks. In my first version, SQLite could write over a frame that one of our queries still needed. The query then failed with "rowids are out of order", or it returned wrong rows without any error.

We cannot prevent this, but we can notice it. The solution has two parts:

1. **Check what you have read.** After each page that comes from the log, liteRust asks two questions. Does the log still have the same header? If SQLite starts the log again, it first writes a new header with a new salt. And do the bytes of the page have the checksum from the start of the snapshot? Only if both answers are yes, this is our version of the page.
2. **Read the page from another place.** SQLite writes over old frames only when all of them are in the database file. And on Windows, it cannot write into this file while we have our shared lock. So the database file now has exactly the state of our snapshot, and it stays like this until we are finished. The query goes on there, and nobody notices anything.

**My first two versions of the check were wrong.** Both times, all tests passed. Both times, an independent review found the mistake.

**The first version trusted the order of two writes.** It read the page, and then looked at the header of the frame again. An older SQLite writes the header first and the page after it. So if the header is still the old one, the page must be old too. But SQLite 3.55, which the tests use, writes the page first, and the header after it:

```text
SQLite    writes the new page into frame 3
liteRust  reads the page of frame 3, and then its header. The header is still the old one, so "nothing has changed"
SQLite    writes the new header of frame 3
```

In a test with two threads, 84 of 1,860 snapshots had wrong rows.

**The second version trusted only the checksum of the page.** The bytes are either ours or not, so the order does not matter. This sounds safe, but look at some transfers between two accounts on the same page:

```console
python labs/lesson08_checksum.py
```

```text
0 from account 1 to 2    60 and 60   ab885363 8bffac28
32 from account 1 to 2   28 and 92   ab885363 8bffac28
31 from account 1 to 2   29 and 91   1b885363 a3ffac28
16 from account 1 to 2   44 and 76   ab885363 0bffac28
16 from account 1 to 3   44 and 76   ab885363 8bffac28
```

If you move 32 from account 1 to account 2, the page has other rows and the same checksum. The checksum is a sum in which each number of four bytes has a factor, and the factors are the Fibonacci numbers. The balances are in the highest byte of such a number. There, a change of 32 counts as 2^29. The sum has only 32 bits, so only the last three bits of the factor matter:

```text
Fibonacci numbers    1  1  2  3  5  8  13  21  34  55  89  144  233  377  610
the last three bits  1  1  2  3  5  0   5   5   2   7   1    0    1    1    2
```

They repeat after 12 numbers, which are 48 bytes, and a row of this table has 48 bytes. So both accounts have the same factor. One balance is 32 smaller, the other one is 32 larger, and the sum stays the same. In a test with random transfers, 114 of 1,477 snapshots had wrong rows.

**A checksum answers "is this damaged?", and not "is this the same version?"** Damage is random, but a transfer is not. The second question is the job of the salt, which is a new number for each new log. So the check now asks both questions. The header alone would not be enough either. That SQLite writes it first is again only an order, and you will now see a case in which the header stays the same. **Use each part of a format for the question that it was made for.**

There is one case in which the second part does not work. If somebody kills SQLite in the middle of a commit, the log can have a complete commit that SQLite itself does not know. [Lesson 12b](12b-faster-commits.md#my-rule-was-wrong) tells this story. The next commit goes over its frames, but the header of the log stays the same, and nobody has copied the frames. Here only the checksum notices the change. If a query needs such a frame, its snapshot is gone, and the only right answer is the error "database is locked".

So liteRust goes to the database file only if the log has a new header, and if SQLite knew all frames of our snapshot. To find this out, liteRust compares the end of its snapshot with the last checksum in the list of SQLite, which is in the `-shm` file.

Both parts of the check need about 5 µs for a page of 4 KB. A [separate page](../benchmarks/step-08-log-check.md) has the numbers.

You will find this idea in many places: **do the work without a lock, and check at the end whether somebody has disturbed you.** It is cheap if this happens rarely, and you must know what to do when it happens.

## When a commit fails

A full disk is not a crash. The program goes on, and it has told its user "this was not saved". So the transaction must not come back later.

But it could. If `sync` returns an error, all frames may still be in the file, with the commit mark. The next open would find a complete transaction. So after an error, liteRust cuts the log back to its old end, and waits for the disk.

There is one more danger. Another connection may already read the frames of the failed commit. If we cut them, the next commit writes other frames in the same places, and the snapshot of this reader changes under its feet. So we cut the log only if we get an exclusive lock on the database, which means that nobody is reading.

If we cannot cut the log, nobody knows whether the transaction will survive. Our connection then returns only errors, until you open the database again and the recovery decides.

## A transaction with many statements

Between `BEGIN` and `COMMIT`, the changed pages stay in the cache. `ROLLBACK` forgets them, which costs almost nothing.

One case is harder. If the third statement fails, the first two must stay. A page can have changes from all three. So before a statement changes a page, the cache keeps the version from before the statement. `undo` puts the old versions back.

`Page` is an `Rc<[u8]>`, so keeping the old version copies only a pointer. `Rc::make_mut` makes a real copy when the first change arrives, because then the page has two owners.

Lesson 7 had five words for a wrong row. Now all of them have a meaning of their own:

| Words | What the machine undoes |
|-------|--------------------------|
| `OR FAIL` | `Undo::Nothing` |
| `OR ABORT`, the default | `Undo::Statement` |
| `OR ROLLBACK` | `Undo::Transaction` |

`OR IGNORE` and `OR REPLACE` do not fail, so they have nothing to undo.

## A new database

`Pager::create` writes one page, which is an empty database, and calls `sync`. After that, the first transaction is like all others and goes into the log.

It is tempting to write the first transaction directly into the new file, because there is nothing to lose. An earlier version of this step did that, and it was wrong. If such a commit failed, some of its pages stayed in the file, and the next commit could mix with them. One rule without an exception is shorter and safer.

## Rust ideas in this step

**A guard gives back the lock.** `snapshot()` returns a `Snapshot`, and its `Drop` ends the read transaction. A query holds the guard in its `Rows`. If you stop in the middle of a loop, or if `?` leaves the function, the lock is still released. This pattern is called RAII, and `MutexGuard` works the same way.

**The borrow checker knows about transactions.** `snapshot(&self)` borrows the pager, and `commit(&mut self)` needs it alone. So this connection cannot commit while one of its own queries is open. SQLite has to check that while the program runs.

**Two kinds of shared change.** The header is in a `Cell`, because it is small and `Copy`: you take it out and put a new one in. The cache is in a `RefCell`, because you want to change it in place. A `Cell` can never panic, and a `RefCell` can.

**An enum for the state of the locks.** `Access` is `None`, `Read`, or `Write(file)`. The variant `Write` owns the locked file, so there is no way to be a writer without a lock.

**A trait for the files.** `Disk` opens files by their role: `Database`, `Log`, `Journal`, or `Lock`. The tests have a disk in memory, where each clone is another connection. It can write down every operation, and it can fail at any of them.

**Randomness without a crate.** The standard library has no random numbers. But each `HashMap` needs random keys, so `RandomState` gives us enough for a salt. Do not use this for passwords.

## How this step is tested

**The main test** runs a script with 13 steps on a disk that writes down each operation. Then it builds the disk as a crash would leave it, after each operation, in 14 ways: everything since the last `sync` is there, nothing is there, or a random part of it, sector by sector. liteRust opens each result, and it must find the state before a commit or the state after it. SQLite opens the first three of the 14, and it must find the same state.

| Test | What it proves |
|------|----------------|
| `after_every_crash_a_transaction_is_there_completely_or_not_at_all` | The goal of this step |
| `a_failed_commit_leaves_no_trace` | The disk fails at each possible operation, and the commit does not come back, even if there is a crash after it |
| `a_log_with_pages_of_another_size_is_an_error` | A log that does not fit the database |
| `a_reader_notices_a_new_end_of_the_log` | Frames that we have seen were replaced by others |
| `a_reader_follows_a_log_that_starts_again` | A checkpoint of another connection, and a log that has only a header |
| `a_known_log_does_not_hide_a_new_journal` | We look for a journal at each start, also when the log is there. [Lesson 9b](09b-make-it-faster.md) explains why |
| `the_first_log_waits_until_sqlite_has_finished_reading` | Real SQLite reads while we create the log, and no change is lost. Only on Windows |
| `only_the_first_log_needs_the_database_for_itself` | A reader stops only the first commit, and you can try it again |
| `a_change_between_two_locks_is_not_lost` | SQLite commits or crashes in the gap between our two locks |
| `a_log_that_is_already_there_needs_no_other_lock` | A log with only a header, or one that SQLite continued |
| `a_new_database_does_not_replace_the_one_of_somebody_else` | SQLite uses the empty file before we write the first page |
| `a_read_error_does_not_hide_a_commit` | A read error is reported, and the next query sees the newest state |
| `a_read_error_undoes_only_its_own_statement` | The transaction goes on after an error of the disk |
| `damaged_logs_mean_the_same_as_in_sqlite` | Random damage, and both engines recover the same bytes |
| `both_engines_can_continue_the_log_of_the_other` | SQLite and liteRust take turns with one log |
| `logs_with_the_other_byte_order_work` | Logs from processors that store the high byte first |
| `transactions_work_like_in_sqlite` | A random script with `BEGIN`, `COMMIT`, `ROLLBACK`, and statements that fail |
| `connections_exclude_each_other_like_in_sqlite` | Three connections of each engine do the same 4,800 steps, with the same rows and the same errors |
| `a_running_query_keeps_its_snapshot` | A commit and a checkpoint do not disturb a query |
| `a_transaction_sees_its_own_changes_and_no_others` | Isolation, and a change that is based on old data |
| `a_checkpoint_empties_the_log` | By command, at 1,000 frames, and at the end |
| `a_checkpoint_can_make_the_database_smaller` | SQLite removed pages, and the log still has them |
| `we_do_not_write_while_sqlite_has_the_database_open` | We notice SQLite, also after it crashed |
| `a_checkpoint_waits_until_the_log_is_safe` | A writer was killed before its `sync`, and then the power fails during our checkpoint |
| `a_failed_commit_does_not_disturb_readers` | A reader that saw a failed commit keeps its snapshot |
| `a_lock_does_not_stay_after_an_error` | The disk cannot unlock a file, and other connections still go on |
| `a_connection_without_a_lock_does_not_give_it_back` | A second writer gets an error, and its connection still works later |
| `a_transaction_keeps_its_locks_after_a_failed_commit` | You can try the same commit again |
| `a_statement_notices_a_table_that_somebody_has_just_created` | The tables change after a statement was compiled |
| `a_reader_waits_for_a_checkpoint` | A short lock is no error for a reader |
| `a_transaction_keeps_its_snapshot_when_the_log_starts_again` | Real SQLite writes over old frames, after each of its four kinds of checkpoints |
| `a_running_query_keeps_its_snapshot_when_the_log_starts_again` | The same in the middle of a query |
| `sqlite_can_start_the_log_again_at_any_moment` | SQLite works before the first operation of a transaction, then before the second one, and so on. It does seven different things, and somebody kills it in three of them. The transaction sees everything or nothing of its work, also with two queries that read in the background |
| `snapshots_stay_right_while_sqlite_works` | Two readers and one SQLite do 3,600 random things, and a simple model knows every row |
| `half_a_frame_is_not_a_page` | A frame with a new header and an old page, and one with a new page and an old header |
| `a_page_can_change_without_the_header_of_its_frame` | SQLite corrects some headers only at the commit |
| `an_unfinished_commit_that_disappears_is_an_error` | SQLite writes over a commit that it does not know, once with the old header of the log and once with a new one. The error is better than wrong rows |
| `our_own_frames_stay_where_they_are` | SQLite opens the database after our commit, and most of our pages are only in the log |
| `a_shorter_commit_replaces_an_unfinished_one` | The last frame that we know is still there, but not the ones before |
| `a_transfer_can_keep_the_checksum` | The transfer of 32 from above, in the middle of our transaction |
| `a_damaged_page_does_not_bring_back_an_old_one` | A page has a wrong bit, and the database file has only its older version. The error is better |
| `a_damaged_frame_is_the_end_of_the_log` | SQLite ignores all frames behind a damaged one. So our next commit goes over it, and not to the end |
| `rows_do_not_use_the_reserved_bytes_in_the_log` | The checksum needs the whole page, but the rows end before the reserved bytes |
| `a_new_database_is_complete_or_no_database` | A crash while a database is created |

**What the comparison found.** This time, nothing. Our transactions gave the same rows and errors as SQLite at the first run, even with three connections. All mistakes were in places where no comparison looks: errors of the disk, and crashes. I found the first one when I read my own code again. After a read error at the start of a query, the next query showed the old rows, without any error. A database may report an error, but it must never be silently old.

**Planted bugs.** I put 127 small mistakes into the code, one at a time. At first, the tests missed 28 of the first 105. Most of them were in rare cases, such as logs with the other byte order, or a page that the database no longer has. The review below changed the code, and I planted bugs in the new parts too. Six of them survived at first. Three needed a special moment: somebody creates a table after we have compiled a statement, but before we have the lock. Now the tests notice all except two, and these two change nothing that a user can see.

**An independent review.** A second reviewer wrote a simulation of its own. In it, several connections work on one disk, and the disk returns errors, kills programs, and loses power at random moments. This found mistakes that my crash test could not see, because that test has only one connection, and its disk returns no errors before the crash:

- **A checkpoint of frames that were not safe.** Step 1 of the checkpoint was missing. I had thought only about our own commits, and those are always safe.
- **An old log could come back in part.** I had a `sync` after the cut, so I believed that the log was certainly empty at the next commit. But this `sync` can fail, or somebody can kill the program before it. Now the next commit protects itself, whatever happened before.
- **A failed commit disturbed readers.** We cut the frames that a reader was using.
- **The first commit of a new database could mix with a failed one.** This is why the special case is gone.
- **A failed unlock was ignored.** The connection could then block all others. Now it closes the file, which also gives back the lock.
- **On Linux and macOS, a new file can lose its name.** The `sync` of a file saves its content, but the name belongs to the directory, which needs a `sync` too.

After the changes, I ran the same simulation again. It made about 69,000 commits and 4,000 power failures, and found no wrong state.

## What is missing

- **liteRust and SQLite at the same time.** Use one program after the other. On Windows, the locks make sure that only one of them writes, and a query keeps [its snapshot](#when-sqlite-starts-the-log-again). But a checkpoint of SQLite fails with "disk I/O error" while liteRust is reading, after it has tried for more than a second. On Linux and macOS, there are two kinds of locks that do not see each other at all. So the first log can hide a change of SQLite, and SQLite can change the database file while a query of liteRust is reading it.
- **A very rare mix of accidents.** Somebody kills SQLite in the middle of a commit, a liteRust query reads this commit, the next commit goes over its frames, and the two versions of a page have the same checksum. Then the query can return wrong rows. I know no way to notice this from the file.
- **Waiting for a writer.** "database is locked" comes at once. SQLite can wait and try again, with `PRAGMA busy_timeout`.
- **A checkpoint while others read.** SQLite can copy a part of the log while readers are active, because it knows which frame each reader needs. We wait until nobody reads. If there is always a reader, our log grows without a limit.
- **Shared memory.** SQLite keeps the index of the log in the `-shm` file, and all connections use it. Each of our connections builds its own index. For us, the file is only something to lock, and it stays empty.
- **Large transactions.** All changed pages must fit into memory.
- **A commit that is visible too early.** Our readers find new frames in the file, and that can be a moment before the `sync` ends. If the power fails at exactly this moment, a reader has seen a change that never happened. SQLite tells its readers about a commit through shared memory, and by default only after the `sync`.
- **`SAVEPOINT`**, which is a transaction inside a transaction.
- **Rollback journals.** If SQLite crashed in its older mode, a `-journal` file has the old pages. We refuse the database, and you must open it with SQLite once.
- **Other modes.** A change by liteRust always switches the database to the log, and SQLite then uses it too. `PRAGMA journal_mode = DELETE` in SQLite switches back.
- **Two empty files.** `-wal` and `-shm` stay after the program ends. You can delete them when nobody uses the database, and SQLite does it by itself.

## Compare with Turso

These names are in [`core/storage/wal.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/storage/wal.rs):

- **`find_frame`** looks up a page in the index of the log. It has a second argument, the last frame that the reader may see. All connections share one index there, so it must keep every version of a page.
- **`begin_read_tx`** and **`begin_write_tx`** are our `snapshot` and `begin_write`.
- **`read_locks`** has five places, as in SQLite. A reader writes the number of its last frame into one of them. `determine_max_safe_checkpoint_frame` uses these numbers, so a checkpoint can run while others read.
- **`CheckpointMode`** has the four modes of SQLite. Ours is most like `Truncate`, except that it never waits.
- **`truncate_log`** cuts the log to 0 and then waits for the disk. We wait at the next commit instead, when we write the new header. A comment there says that the database file must be safe first, which is our step 3.

## Exercises

1. The log has the frames `1, 2*, 3, 2*, 1, 3`, where `*` is a commit. Which frame has page 1, which one has page 2, and which one has page 3?

	<details><summary>Answer</summary>

	Page 1 is in frame 1, page 2 is in frame 4, and page 3 is in frame 3. The last two frames have no commit, so they do not count.

	</details>

2. Run `python labs/lesson08_wal.py 1` and `python labs/lesson08_wal.py 4`. What does SQLite see, and why?

	<details><summary>Answer</summary>

	With damage in frame 1, SQLite sees no fruit at all, although three good frames follow. With damage in frame 4, it sees the apple. A damaged frame ends the log, so the place of the damage decides how much is lost.

	</details>

3. Each frame has its place in the file. Could a commit write the last frame first, with the commit mark, then the other frames, and then call `sync` once?

	<details><summary>Answer</summary>

	Yes, if it calculates all checksums before. The checksum of the last frame covers the others, so the mark means nothing until all of them are there. The disk is allowed to change the order anyway, so the format must survive this. A log without chained checksums would need a second `sync` before the mark.

	</details>

4. In `Wal::append`, remove the `sync` at the end. Which test fails? Would you notice the mistake without this test?

	<details><summary>Answer</summary>

	`after_every_crash_a_transaction_is_there_completely_or_not_at_all` fails, because a commit that returned success is missing after a crash. In daily use, you would notice nothing. Killing the program does not show it either, because the operating system still has the data. Only a power failure does.

	</details>

5. Why does a transaction not see the commits of others after its first `SELECT`, but it does see them between `BEGIN` and this first `SELECT`?

	<details><summary>Answer</summary>

	`BEGIN` alone does not read anything. The snapshot starts with the first statement that needs data. SQLite calls this a deferred transaction.

	</details>

6. A backup program copies `bank.db`, but not `bank.db-wal`. What can happen?

	<details><summary>Answer</summary>

	The copy can lack the newest transactions, because they are only in the log. If a checkpoint runs during the copy, it is worse: the copy can have some new pages and some old ones. SQLite has a backup function for this reason. Without it, close all programs first, and copy both files.

	</details>

## Read more

- [Write-ahead logging](https://www.sqlite.org/wal.html) in the SQLite manual
- [The format of the log](https://www.sqlite.org/fileformat2.html#walformat), section 4 of the file format
- [Isolation in SQLite](https://www.sqlite.org/isolation.html)
- [How to corrupt a database](https://www.sqlite.org/howtocorrupt.html), a list of mistakes that programs really made
- [How SQLite is tested](https://www.sqlite.org/testing.html), with its own crash tests
