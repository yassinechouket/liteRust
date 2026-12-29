# Lesson 12. Concurrent writers

After this lesson, you can explain how many transactions change one database at the same time without waiting for each other, how a database notices that two of them are in conflict, and why it can still allow a result that no single transaction wanted.

Until now, liteRust had one writer at a time, like SQLite. Now there is `BEGIN CONCURRENT`, as in Turso. New versions of rows live in memory, next to the B-trees, and a second log makes them safe.

| File | Job |
|------|-----|
| [`src/mvcc.rs`](../../src/mvcc.rs) | The version store: the versions of each row, the clock, the search for conflicts, and whose turn it is |
| [`src/mvcc/cursor.rs`](../../src/mvcc/cursor.rs) | One cursor that sees a B-tree and the new versions as one |
| [`src/mvcc/log.rs`](../../src/mvcc/log.rs) | The bytes of the row log |
| [`src/mvcc/connection.rs`](../../src/mvcc/connection.rs) | What a connection does with the files: join, commit, move rows into the B-trees, and repair after a crash |
| [`src/mvcc/key.rs`](../../src/mvcc/key.rs) | Rows and index entries as keys that can be compared as bytes |
| [`examples/bank.rs`](../../examples/bank.rs) | Two people and then 8 threads who move coins between accounts |

## Try it first

```console
cargo run --release --example bank
```

```text
Ada changes account 1, and Linus changes account 2

                                                           Ada sees   Linus sees
Ada    BEGIN CONCURRENT                                    100 100    100 100
Linus  BEGIN CONCURRENT                                    100 100    100 100
Ada    UPDATE accounts SET coins = coins - 5 WHERE id = 1  95 100     100 100
Linus  UPDATE accounts SET coins = coins + 5 WHERE id = 2  95 100     100 105
Ada    COMMIT                                              95 100     100 105
Linus  COMMIT                                              95 105     95 105

Ada changes account 1, and Linus changes account 1

                                                           Ada sees   Linus sees
Ada    BEGIN CONCURRENT                                    95 105     95 105
Linus  BEGIN CONCURRENT                                    95 105     95 105
Ada    UPDATE accounts SET coins = coins - 5 WHERE id = 1  90 105     95 105
Linus  UPDATE accounts SET coins = coins + 5 WHERE id = 1  90 105     100 105
Ada    COMMIT                                              90 105     100 105
Linus  COMMIT                                              90 105     90 105
       error: another transaction has changed the same row
```

Both have the same start in the two stories. In the first one, they change different rows, and both can commit. In the second one, they change the same row. Ada commits first, so Linus gets an error, and has to start again.

Look at the column "Linus sees" in the first story. After Ada's `COMMIT`, Linus still sees the old value of account 1. Each transaction has a **snapshot**, and it stays the same until the transaction ends.

Then the example starts 8 threads, and each one makes 200 transfers:

```text
8 threads, each makes 200 transfers of 1 coin

accounts   transfers   conflicts   coins before   coins after     time
       2        1600        7375            200           200  2849 ms
      10        1600        2668           1000          1000  1448 ms
     100        1600         274          10000         10000   664 ms
   10000        1600           5        1000000       1000000   606 ms
```

Your numbers will be different, because the threads never run in the same order twice. But the coins must always be the same before and after. With 2 accounts, almost every transaction meets another one, and has to start again several times. With 10,000 accounts, this almost never happens.

## The problem: one lock for everything

A transaction in lesson 8 takes the write lock with its first change, and keeps it until the end. All other writers wait, even if they want a completely different row:

```text
one writer          A: BEGIN ■ change row 1 ■ sync ■
                    B: BEGIN ░░░░░░░░ waits ░░░░░░░░ ■ change row 2 ■ sync ■

many writers        A: BEGIN ■ change row 1 ■ sync ■
                    B: BEGIN ■ change row 2 ■ sync ■
```

SQLite cannot allow this, because its log contains whole pages. Rows 1 and 2 are probably on the same page. If A and B both write a new version of this page, the second one overwrites the change of the first one.

So the first idea of this step is: **do not compare pages, compare rows**. The second idea is about waiting. There are two ways to handle two people who want the same row:

| | Pessimistic | Optimistic |
|---|---|---|
| The rule | Lock a row before you change it. Others wait | Change it without asking. At the end, look whether somebody else was faster |
| If there is no conflict | The locks cost time | Almost nothing to do |
| If there is a conflict | Somebody waits | Somebody has worked for nothing, and starts again |
| Problem | Deadlocks: A waits for B, and B waits for A | A row that everybody wants, see [above](#try-it-first) |

This step is optimistic. Its name is **multi-version concurrency control**, or **MVCC**.

## Algorithm 1. Versions with a time

The store does not overwrite a row. It adds a new version, together with the number of the commit that has created it:

```text
account 1     time 0: 100     time 1: 95     time 4: 90
account 2     time 0: 100     time 1: 105
```

This number is the **clock** of the store. It is not a real time. It only counts the commits. Each transaction notes the clock when it starts, and then one rule decides what it sees:

> A transaction sees the newest version that is not younger than its start.

A transaction that started at time 3 sees 95 for account 1, no matter how many commits come after it. Nobody has to wait for this, and nobody has to copy the database. In the code, the versions of a row are a small list, and the search goes from the newest to the oldest:

```rust
let version = versions.find(|version| version.begin <= self.start.time);
```

The changes of a running transaction are not in the store. They are in a map that belongs to the transaction, so nobody else can see them by accident. A rollback only throws the map away.

A deleted row also needs a version, which says "deleted". Otherwise, nobody could know whether the row is gone, or whether the store has just never heard of it. Such a version is often called a **tombstone**.

The first lab has the whole idea in 40 lines of Python:

```console
python labs/lesson12_versions.py
```

```text
1. An old transaction keeps its view
  coins  time 0: 100  time 1: 105  time 2: 110  time 3: 115
  the old transaction sees 100
  a new transaction sees   115
2. Two transactions add 5 to the same row
  a: ok, time 4
  b: conflict: coins has a version from time 4
  b: ok, time 5
  coins: 125
3. Two doctors want to go home, but one of them must stay
  Ada:   ok, time 1
  Linus: ok, time 2
  Ada is at home, Linus is at home
```

## Algorithm 2. The first one wins

At `COMMIT`, the store looks at each row that the transaction has changed. If its newest version is younger than the start of the transaction, somebody else was faster. Then the transaction fails with the error "another transaction has changed the same row".

Why is this necessary? Both transactions in the second part of the lab have read 115, and both want to write 120. Without the check, there would be 120 coins at the end, and not 125. The second one overwrites a change that it has never seen. This is called a **lost update**.

The check and the new versions are one step under one lock. If two transactions could look at the same time, both would see no conflict. This is the only moment in which transactions have to stand in line, and it needs no disk.

### Two rows that must not both exist

The check has a hole. Two transactions add a user with the name "Eve", and the names must be unique. These are two different rows, so no row has a newer version. Each transaction has also looked into the unique index, but it could not see the entry of the other one.

A row that appears in the result of a search only because somebody else has added it is called a **phantom**. So the store has a second check. If an index is unique, and somebody else has added an entry with the same values since the start, this is a conflict too. For this, the transaction notes which indexes it has asked for duplicates.

### Two people who both take the last one

In the third part of the lab, one of two doctors has to stay. Each one looks at the other, sees that the other works, and goes home. Both commit, because they have changed different rows. In the end, nobody is there.

No transaction has done anything wrong. If they had run one after the other, in any order, the second one would have stayed. This is called **write skew**, and it is the price of comparing only what a transaction *writes*. The guarantee of our store has a name:

| Guarantee | What can go wrong |
|---|---|
| **Snapshot isolation**: everybody works with a consistent state, and no update is lost | Write skew |
| **Serializable**: the result is as if all had run one after the other | Nothing. But the database must also check what a transaction has *read* |

SQLite is serializable, because it has only one writer. Turso with `BEGIN CONCURRENT` has snapshot isolation, and so do we. If your program has a rule about several rows, there is a simple way out: both transactions must change a common row. Exercise 2 does this.

## Algorithm 3. One cursor for two places

A query must see the rows of the B-tree and the versions of the store as one table. Both are sorted by the same key, so the cursor only has to compare the two next ones, as in the merge sort of [lesson 10](10-sort-group-and-join.md):

```text
tree:      1   2   3       5
changes:       2'      4   5 (deleted)
rows:      1   2'  3   4
```

- The smaller key comes first.
- If both have the same key, the change wins, and the cursor skips the row of the tree.
- If the change says "deleted", the cursor skips both.

`Merged` in `src/mvcc/cursor.rs` does this for tables and for indexes. The machine and the compiler do not notice anything. A program that searches an index, sorts, and joins is the same program as before, only with other cursors.

An index makes one thing harder: which of two entries comes first? The rules are long: `NULL` before numbers, numbers before texts, `NOCASE`, `DESC`. But the sorter of lesson 10 already turns values into bytes that have the right order. So each index entry in the store has such a key, and a comparison is only a comparison of bytes.

### Which rowid is free?

Two transactions insert a row. Each one looks for the largest rowid in the table, finds 7, and takes 8. Now they have a conflict, although nobody wanted the same row. So the store remembers the largest rowid that it has given to somebody, and everybody gets another one. After a rollback, there is a gap. Nobody needs rowids without gaps.

## Algorithm 4. A log of rows, and one sync for many

The versions are in memory, so a crash would destroy them. The page log of [lesson 8](08-transactions-and-recovery.md) cannot help, because it has whole pages, and the changes of two transactions can belong to the same page. So there is a second log, in the file `-log`, with rows:

```text
| header | transaction | transaction | ...

header:       "liteRust" | salt | checksum                   8 bytes each
transaction:  length | changes | zeros | checksum            a multiple of 8 bytes
change:       tree | deleted? | key length | key | record length | record
```

A log of pages says what the bytes are. A log of rows says what has happened. This makes it small: to change one number in one row, the page log needs 4,120 bytes, and the row log needs about 40.

You can look into it. With a file name, the example commits two transactions and then ends without closing the database, like a crash:

```console
cargo run --example bank crash.db
python labs/lesson12_rowlog.py crash.db
```

```text
Two transactions are in crash.db-log
mode in the header of the database file: 2
mode in page 1 of the page log: 254
the log starts with liteRust
transaction at byte 24, 32 bytes
  tree 2, row 1: [None, 95]
transaction at byte 56, 48 bytes
  tree 2, row 2: deleted
  tree 2, row 4: [None, 200]
```

The database file still has the usual number for its mode, but the newest page 1 is in the page log, and has another one. We will see [why](#nobody-else-may-read-the-file).

Now open the file with liteRust, and look at the accounts. The first connection finds the log, and repairs the database:

```console
echo "SELECT * FROM accounts" | cargo run -- crash.db
```

### Group commit

The slowest part of a small transaction is `sync`, the wait until the disk has really written everything. One thread can only commit as often as the disk can sync. But a sync does not care how many bytes it writes. So several transactions can share one:

```text
A   ■ into the queue ■ write and sync A ░░░░░░░░░ ■ done
B       ■ into the queue ░░░ waits ░░░░░░░░░░░░░░ ■ write and sync B, C, D ░░░░░░ ■ done
C          ■ into the queue ░░░ waits ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░ ■ done
D                ■ into the queue ░░░ waits ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░ ■ done
```

1. A transaction that has passed the check puts its bytes into a queue.
2. If nobody is writing, it becomes the **leader**. It takes the whole queue, and writes it with one sync.
3. Otherwise, it waits until its commit is on the disk, or until it can be the next leader.

Nobody plans the groups. While the disk works, the queue grows. The slower the disk is, the larger the groups get.

There is a trap. When does a commit become visible for others? If it were visible at once, somebody could read a row, tell a customer about it, and then the power fails and the row never existed. So the store has two clocks. `last` is the time of the newest commit, and `now` is the time of the newest commit that is safe on the disk. New transactions start with `now`.

## Algorithm 5. Back into the B-trees

The store and its log cannot grow forever. When the log has more than 1 MB, a connection moves everything into the B-trees. The newest version of each row goes there, all in one transaction of the page log from lesson 8. Then the row log starts again from the beginning.

### Running transactions do not notice

A transaction that is still running has a snapshot of the old pages. Lesson 8 makes this possible, because the page log keeps old pages as long as somebody needs them. So this transaction still has to find the newer rows in the store, while a new transaction finds them in the B-tree.

For this reason, each start has two numbers:

```rust
struct Start {
	/// The commits up to this time.
	time: u64,
	/// Its snapshot of the B-trees has the commits up to this time.
	merged: u64,
}
```

From the store, a transaction needs only the versions between the two. Everything up to `merged` is in its pages, and everything after `time` is in the future.

### When is a version garbage?

A version can go away when nobody can see it any more. The oldest running transaction decides. All later ones see the same version of a row, or a newer one:

```text
versions of a row        time 1    time 4    time 7    time 9
oldest transaction                      started at time 5
still needed                       time 4    time 7    time 9
```

The version of time 4 can also go away if the oldest transaction finds it in its B-trees. When the last transaction ends and everything is in the B-trees, the store is empty.

This also shows the weakness of MVCC. One transaction that somebody forgot to close keeps all versions after it alive.

### What if the computer crashes in the middle?

The order of the steps has to survive a crash at every point:

| Step | After a crash here |
|---|---|
| 1. Commit all rows into the B-trees | The page log ignores the unfinished commit. The row log still has everything |
| 2. Write a new header with another salt into the row log | The B-trees and the old row log both have the rows. The repair makes the changes again |
| 3. Cut off the old transactions | They are still in the file, but their checksums do not fit the new salt |

After a crash in step 2, the repair does everything twice. This is only safe because our log says "row 1 *is* 95", and not "take 5 away from row 1". The first kind of change gives the same result, no matter how often you do it. Such an operation is **idempotent**, and it makes a repair much simpler.

## Who may do what, and when?

The versions are behind one `Mutex`. Nobody keeps this lock while the disk works. For the files, there is a second rule, the **turn**:

| Turn | Who has it | What others can do |
|---|---|---|
| `Log` | The leader of a group commit | Start, read, and join the next group |
| `Trees` | Somebody who moves rows into the B-trees | Read. To start or to commit, they wait a moment |
| `Exclusive` | A transaction that changes tables, such as `CREATE TABLE`, or a plain `BEGIN` | Start and read. A `COMMIT` with changes gets the error "database is locked", and can try again |

The store knows the versions of rows, but not the versions of tables. So a `CREATE TABLE` works directly with the B-trees, as in the steps before. After it, the store acts as if every row had changed, and all older transactions with changes fail.

### Nobody else may read the file

While a store is open, the newest rows are not in the B-trees. If SQLite opened the file now, it would show old rows and not know it. This would be worse than an error. So liteRust writes a number into the header that SQLite does not know. SQLite then says "file is not a database".

SQLite uses the numbers 1 and 2 at this place, and Turso uses 255. We use 254, because our log has another format than Turso's. When the last connection closes, it moves all rows into the B-trees, and writes the old number again. After that, SQLite can read the file as before.

### A lock that SQLite cannot delete

Only one store may work with a file at a time, so a store needs a lock. In my first version, all its connections had a shared lock on the `-shm` file, because every writer since [lesson 8](08-transactions-and-recovery.md#who-has-to-wait) locks this file. All tests passed. But the `-shm` file also belongs to SQLite:

```text
store A   has its lock on bank.db-shm
SQLite    opens bank.db, and gets the error, because it does not know the number in the header
SQLite    closes, and cleans up: it deletes bank.db-wal and bank.db-shm
store B   creates a new bank.db-shm, and locks it without a problem
```

Now two stores change the same file, and each one overwrites the commits of the other. Store A still has its lock, but on a file that nobody can find any more. **A lock belongs to an open file, and not to its name.** It protects you only if nobody deletes the file.

So a store now has a file of its own, with the ending `-lock`. It is always empty. SQLite does not know it, and leaves it alone. The `-log` file is already there, but it does not work for this: on Windows, a shared lock on a file forbids all writes to it, even your own. liteRust does not delete the `-lock` file either, because this would bring the bug back. Somebody can already have opened the file, and lock it a moment later.

There was a second trap. SQLite can also stay open after its error:

```text
SQLite    opens bank.db, and reads the page log. It has 2 frames. Then SQLite gets the error, and stays open
store A   moves all rows into the B-trees. These are 2 new frames in the page log, and the row log starts again
SQLite    closes. It copies the 2 frames that it knows into the database, and deletes the page log
```

The new rows were in frames 3 and 4, and the row log does not have them any more. So they are gone. The page log needs the same rule as in [lesson 12b](12b-faster-commits.md#my-rule-was-wrong): nobody may write into it while SQLite has an old list of its frames. Ordinary writers always checked this, but a store checked it only once, when it opened. Now it locks the `-shm` file for each change of the B-trees, like all other writers. If SQLite is there, the rows stay in the row log, and move later.

The third trap was in my own repair. SQLite cannot clean up if somebody is reading when it closes. On Windows, it then leaves the `-shm` file behind, with its list of frames. An ordinary writer stops when it finds such a list. But a store must be able to go on, so I let it ignore the list. An independent review showed what can happen then:

```text
store A   writes a commit into the page log. The old list in bank.db-shm does not have it
SQLite    opens bank.db-shm. It tries to get the file for itself, because then it may clear the old list.
          Another program has a lock at this moment, so SQLite believes the list
SQLite    closes. It copies the frames in the list into the database, and deletes the page log
```

With real programs, 3 of 19 runs lost commits in this way. Now the store empties the `-shm` file before it writes. It may do this, because it has the lock, and this shows that no SQLite has the file open. **Do not ignore old data that another program can still believe. Remove it.**

## Rust ideas in this step

**`Rc` stays inside, `Arc` is only between the threads.** The pager of each connection still uses `Rc` and `RefCell`. A connection cannot move to another thread, and it does not have to. Only the store is shared, so only the store has a `Mutex`. The compiler checks this. If you put an `Rc` into the store, the example with threads does not compile any more.

**`Condvar` for "wait until something is different".** A thread that waits for its turn must not ask again and again, because this costs a whole core. With a `Condvar`, it gives back the lock and sleeps in one step, and somebody wakes it up. The rule from [lesson 11](11-async-io-and-simulation.md#do-not-sleep-through-the-bell) counts here too: check the state after each wake-up, and do not trust the event. `wait_while` does this for you.

**A right is a value.** Only a function with a `TurnGuard` can write into the log or change the B-trees. When the guard goes away, the turn ends, also after an early `return` or `?`. So nobody can forget to give it back, and a function that needs the turn says so in its parameters.

**`Weak` for a common start.** All queries that run at the same time on one connection must share one transaction, because the pager has only one snapshot. The connection has a `Weak` to it, and each query has an `Rc`. When the last query ends, the transaction ends, and the `Weak` finds nothing. My first version gave each query its own start. The second query then had a new time and old pages, and could miss rows that had just moved into the B-trees.

**A generic struct for two kinds of trees.** Tables have a rowid, and indexes have entries with values. The merge does not care. `Merged<P>` contains the merge once, and the trait `TreePosition` lists the few things that it has to know about a tree. The compiler creates two versions of it, so there is no price at run time.

## How this step is tested

**The goals of this step** are that two transactions that change different rows both commit, and that two transactions that change the same row do not. The first two tests check exactly this.

| Test | What it proves |
|------|----------------|
| `transactions_that_change_different_rows_both_commit` | The first goal. After the last connection is closed, SQLite sees both changes too |
| `of_two_transactions_that_change_the_same_row_only_one_commits` | The second goal, for `UPDATE`, `DELETE`, and `INSERT` |
| `a_transaction_sees_its_own_changes_and_its_snapshot` | Its own changes at once, and those of others never |
| `two_transactions_can_break_a_rule_that_each_of_them_keeps` | Write skew is possible. If this changes one day, the lesson is wrong |
| `a_running_query_does_not_see_later_commits` | Several queries on one connection share one start |
| `a_transaction_and_its_pages_belong_together` | Somebody moves rows into the B-trees between the start and the snapshot of the pages |
| `new_rows_get_different_rowids` | No conflicts between inserts, also after a rowid that somebody has chosen, and at the largest one |
| `a_unique_index_has_no_doubles_from_two_transactions` | Phantoms. `NULL` and a name that is free again are no conflict |
| `an_error_undoes_only_its_statement` | `OR FAIL`, `OR ROLLBACK`, and the normal case |
| `an_exclusive_transaction_lets_others_read_but_not_commit` | The turn `Exclusive` |
| `a_new_table_ends_older_writers_but_not_older_readers` | `CREATE TABLE` counts as a change of every row |
| `an_exclusive_transaction_wakes_up_those_who_can_go_on` | Who waits for the turn must hear that it is now `Exclusive` |
| `concurrent_transactions_need_the_right_store` | Two stores for one file, or one store for two files |
| `of_two_stores_that_start_together_only_one_works` | Another program comes in between two locks |
| `a_visit_of_sqlite_does_not_let_a_second_store_in` | The lock is still there after SQLite has cleaned up |
| `a_visitor_does_not_delete_newer_commits` | SQLite stays open while the store works, and then the computer crashes |
| `sqlite_does_not_find_a_list_from_before_a_commit` | The third trap. Only on Windows |
| `a_transaction_that_a_visitor_stops_does_not_stop_others` | `BEGIN` must fail at once if the transaction could not change anything |
| `a_store_does_not_start_without_its_mode` | While a store starts, a repair by another connection stops in the middle |
| `visits_at_any_time_lose_no_commit` | Two connections and up to two visitors do 600 random things, with crashes in between |
| `one_of_the_connections_is_the_last_one` | Two connections close at the same time, and one of them must clean up |
| `only_the_last_connection_empties_the_logs` | Who has left the store does not touch the files any more |
| `a_file_of_another_program_stays_as_it_is` | A file with the ending `-log` that is not ours |
| `sqlite_reads_the_file_only_after_the_last_connection_is_closed` | The number in the header, and what happens if SQLite tries it anyway |
| `threads_do_not_lose_updates` | 8 threads, real files, and a sum that must not change |
| `a_panic_in_one_thread_does_not_stop_the_others` | A bug in one thread of the program undoes only the transaction of this thread |
| `an_index_has_one_order_in_the_tree_and_in_the_store` | `DESC`, `NOCASE`, `NULL`, and mixed types, with half of the entries on each side |
| `a_large_log_moves_into_the_b_trees` | The limit of 1 MB, while another transaction is running |
| `rows_reach_the_log_before_the_b_trees` | A commit in the queue, while somebody else moves rows into the B-trees |
| `after_every_crash_the_log_of_rows_has_all_commits` | The disk stops after each operation, and also during the repair. SQLite then reads the file |
| `an_old_log_does_not_come_back` | An old row log is there again, for example from a backup. It must not count, also after a crash |
| `after_a_failed_write_the_store_must_be_opened_again` | An error of the disk at each operation |
| `nobody_overwrites_a_transaction_that_may_be_saved` | The disk fails during an exclusive commit, and the others go on |
| `nobody_goes_on_after_a_panic_in_the_disk` | A panic during a write is as bad as an error |
| `a_forgotten_query_does_not_mix_old_pages_and_new_rows` | Safe Rust allows `mem::forget`, so a query can stay open forever |
| `random_transactions_have_snapshot_isolation` | Four connections do random things, and a simple model knows every result |
| `old_versions_stay_only_while_somebody_can_see_them` | The cleanup: never too early, and never too late |
| `old_versions_go_away_with_the_transaction_that_needs_them` | The end of an old transaction also cleans up |
| `a_search_gives_up_after_a_few_rows` | Versions that nobody can see do not make each search slow |
| `many_commits_share_one_sync` | Ten commits, two syncs |
| `nobody_gets_a_commit_that_the_disk_has_lost` | If the sync of a group fails, all of them fail |

**The second opinion.** SQLite cannot judge these tests, because it has only one writer. So `random_transactions_have_snapshot_isolation` has a model: a simple program that copies the whole table for each transaction. Four connections do random things, and the model says what each of them must see, and which `COMMIT` must fail. Besides the 20 seeds of the test, I ran 300 others with 300 steps each. I also ran them with a cursor that searches the store again after every single row. Everything agreed. At the end of each seed, SQLite checks the file.

**The older SQL tests, with a store.** In a copy of the project, I ran the 63 tests for changes, queries, sorts, and indexes with a version store. Before each test, about half of the rows and index entries were moved, so that the B-tree and the store had different versions. 49 tests passed. I looked at each of the other 14. They read the files directly, damage them, or expect an error that only exists without a store. In none of them did a query return a wrong row.

**Planted bugs.** I put 128 small mistakes into the code, one at a time, such as a search for conflicts that uses `>=` instead of `>`. For 107 of them the first version of the tests was ready, and it missed 20. So I wrote more tests. Now they notice 121 of the 128: 103 because a test fails, and 18 because the program waits forever. I looked at the other seven. Six change no result. For example, SQLite refuses the number 3 in the header in the same way as the number 254. The last one gives back the lock on the file a few microseconds too late, and no test can hit this moment on purpose.

**An independent review.** A second reviewer wrote a disk in memory that several threads can share, stopped threads at chosen moments, and let the disk fail or panic at every place. They found no lost commit, and no damage after a crash. But they found these problems, which are fixed now:

- **The lost wake-up, again.** `BEGIN` first moves all rows into the B-trees, and then its turn changes from `Trees` to `Exclusive`. Readers can go on from this moment, but nobody woke them up. They slept until the end of the transaction. Lesson 11 has a [whole section](11-async-io-and-simulation.md#do-not-sleep-through-the-bell) about this mistake, and I made it again.
- **A panic in one thread stopped everybody.** After a panic during a write, nobody knows what is in the files, so the store must refuse to go on. But my check also counted a panic that had nothing to do with the disk. Now only a panic that *starts* during a turn counts.
- **An `UPDATE` that got slower with each row.** After a merge, versions that only one old transaction needs stay in the store. Every other search walked over all of them. So an `UPDATE` of 20,000 rows looked at about 200 million versions, and needed 2.6 s. Now a search gives up after 16 rows and first asks whether the B-tree has the next row anyway. The end of an old transaction also cleans up. The same `UPDATE` needs 0.1 s.
- **Two connections that close at the same time.** Each one could think that the other was the last one. Then nobody moved the rows into the B-trees, and SQLite could not open the file.

Two things about this review are worth remembering:

- **A suspicion is worth a test.** The reviewer thought that a disk error during the commit of an exclusive transaction could confuse the store, but had no proof. I wrote a test that lets the disk fail at every place. In one of them, a second transaction committed on top of the first one, and the index had four entries for three rows.
- **A fix is new code.** My first fix for the closing connections gave back the lock on the file while it held the `Mutex`. All my tests passed. But the reviewer's disk also panics while it gives back a lock, and then the `Mutex` was broken for everybody. The rule from [above](#who-may-do-what-and-when) had already forbidden this: nobody keeps this lock while the disk works.

## How fast is it?

Each of these threads changes its own rows, and commits each change on its own. The numbers are commits per second, and each commit is safe on the disk:

| Threads | SQLite | liteRust, one writer | liteRust, many writers |
|---|---|---|---|
| 1 | 827 | 454 | 746 |
| 4 | 818 | 457 | 1650 |
| 16 | 822 | 431 | 6431 |

On this SSD, one thread can sync about 900 times per second. So 6,431 commits are only possible because at least seven of them share each sync. The versions alone would not help: without the group commit, 16 threads would wait for the disk one after the other.

SQLite makes about as many commits with 16 threads as with one. But one thread makes almost all of them, while the others sleep and find the database locked again. In the version store, all threads get about the same share.

If all threads want the same row, nothing gets faster. Then seven of eight attempts end with a conflict. The [benchmark page](../benchmarks/step-12-concurrent-writers.md) has all numbers, also for searches through the whole table. It also tells how [my first version](../benchmarks/step-12-concurrent-writers.md#my-first-version-was-unfair) was unfair to SQLite.

## What is missing

- **Serializable transactions.** The store does not know what a transaction has read.
- **Several versions of tables.** Turso allows `CREATE TABLE` in a concurrent transaction. We need the whole database for ourselves.
- **More than one process.** The store is in the memory of one process. A second process gets the error "database is locked".
- **A visitor that stays.** As long as SQLite has the file open, no rows can move into the B-trees. The log and the store grow, and `CREATE TABLE` and `BEGIN` return an error. If the store closes in this time, its rows stay in the row log. SQLite can read the file again only after liteRust has opened it once more.
- **SQLite next to a store on Linux and macOS.** There, the two programs do not see each other's locks, as [lesson 8](08-transactions-and-recovery.md#what-is-missing) explains. If SQLite closes the file at the wrong moment, it can still change the pages under a running transaction. So open the file with SQLite only after the store is closed.
- **A commit that does not hold up the others.** The search for conflicts is behind one lock. Exercise 4 is about this.
- **A check of the index.** Without a store, a change notices if an index does not have the old entry, and reports a damaged database. With a store, it only notes that this entry is deleted.
- **Savepoints.** `SAVEPOINT` could undo a part of a transaction. A statement that fails already does this on its own.

## Compare with Turso

- **[The design](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/mvcc/mod.rs)** is the same. Both follow the paper "High-Performance Concurrency Control Mechanisms for Main-Memory Databases" from 2011. The system in the paper became part of Microsoft SQL Server, with the name Hekaton.
- **[`RowVersion`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/mvcc/database/mod.rs)** has a begin and an end. We only store the begin, because a version ends when the next one begins.
- **Changes are visible earlier.** In Turso, a transaction puts its new versions into the store at once, with its own number in the place of the time. So another transaction can notice a conflict at the `UPDATE`, and not only at the `COMMIT`. In exchange, everybody who finds such a number has to ask for the state of its transaction: `Active`, `Preparing`, `Committed`, `Aborted`, or `Terminated`.
- **[`clock.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/mvcc/clock.rs)** gives a time to each commit. In Turso, others can see a commit before it is safe on the disk. They depend on it, and must fail if it fails. This is called a speculative read. We wait with `now` until the commit is safe, which is simpler, but a new transaction sees it later.
- **[`group_commit.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/mvcc/database/group_commit.rs)** has a queue with a ticket for each commit. The leader works with async I/O, so the waiting transactions do not need threads.
- **[`logical_log.rs`](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/core/mvcc/persistent_storage/logical_log.rs)** is our row log, also in a file with the ending `-log`. It has a salt too, and Turso can encrypt it.
- **`gc_version_chain`** removes old versions. `compute_lwm` finds the "low water mark", which is the start of our oldest transaction.
- **[The documentation](https://github.com/tursodatabase/turso/blob/8f48234efdc304a38ef53735082b6666cbe9221c/docs/sql-reference/statements/transactions.mdx)** of `BEGIN CONCURRENT` explains write skew, and recommends the same way out as we do. The snapshot starts with the first statement after `BEGIN CONCURRENT`, and in liteRust with the `BEGIN` itself.

## Exercises

1. In the second part of `labs/lesson12_versions.py`, remove the check in `commit`. Which number of coins do you get, and why?
2. In the third part of the lab, make sure that one doctor stays, without a change in `Store` or `Transaction`. Add a row that both have to change.
3. Turn `Transaction` in the lab into a serializable one: note each key that a transaction reads, and check these keys at `commit` too. Which part of the lab changes? Then think about the price. What happens to a long report that reads every row, and changes one?
4. Eight threads commit, each to its own table. At which places in `commit` in `src/mvcc.rs` do they still wait for each other? Which of them would go away if each table had its own `Mutex`?
5. Somebody writes `BEGIN CONCURRENT; SELECT count(*) FROM accounts;` in a terminal, and goes home. The other connections work all night. What grows in memory, what grows on the disk, and what stays small?

<details>
<summary>Answers</summary>

1. You get 120. Both transactions have read 115, and the second one overwrites the 120 of the first one with its own 120.
2. Add a row to the store, for example `"plan": 0`. Each transaction that changes a doctor also writes `transaction.read("plan") + 1` into it. Now both change the same row, so the second one fails. When it starts again, it sees that the other doctor is at home, and stays.
3. Add `self.reads = set()`, put each key into it in `read`, and let `commit` check `self.reads | self.changes.keys()`. Now Linus gets the error `conflict: Ada has a version from time 1`. The first two parts do not change. The long report has read every row, so it fails if anybody has changed anything in the meantime. On a busy database, it may never succeed. Real systems need better ideas, such as Serializable Snapshot Isolation in PostgreSQL.
4. They wait for the `Mutex` in `wait_while`, `find_conflict`, and `add_versions`, and for the leader who writes the log. A `Mutex` for each table would help with the search for conflicts and with the new versions. The clock and the queue stay common, because all commits must have one order in the log. But both need only a moment, and thanks to the group commit, the wait for the disk is shared.
5. In memory, the store must keep every version since the start of the transaction, because of the rule for the oldest one. On the disk, the page log grows. The old pages in the database file must stay as they are for the old snapshot, so nobody can empty the page log. The row log stays small, because everything in it moves into the B-trees every 1 MB. I tried it with 200,000 commits in a table of 100,000 rows. At the end, the store had 200,000 versions, and the page log had 34 MB. Without the open transaction, there were at most 13,000 versions, and the page log had less than 4 MB.

</details>

## The end of the plan

This was the last step of the plan. Only a short [extra lesson](12b-faster-commits.md) follows, which makes a single writer faster. The [plan](../../PLAN.md) started with 100 bytes at the beginning of a file. Now there is a program that understands SQL, chooses an index, sorts more rows than fit into memory, survives a crash, and lets many threads write at the same time. And real SQLite can still read its files.

Three ideas came back in almost every lesson:

- **Order is worth a lot.** B-trees, index keys, the sorter, and the merge of this lesson all live from it.
- **Write the new state next to the old one, and then switch.** This is how the page log, the row log, and the versions work. Nothing is ever half finished for others.
- **A test needs a second opinion.** It can be SQLite, a simple model, or a disk that fails at each step in turn.

If you want to go on, good next steps are a real asynchronous disk ([lesson 11](11-async-io-and-simulation.md#what-is-missing)), serializable transactions, or window functions. The source of Turso should now be readable. You know what the parts are for.
