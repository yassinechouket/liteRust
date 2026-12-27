//! Lets several connections change one database at the same time.
//!
//! ```console
//! cargo run --release --example bank
//! cargo run --example bank crash.db
//! ```
//!
//! The first part shows two transactions step by step. In the second part, 8 threads move money
//! between accounts, and the sum of all accounts must stay the same.
//!
//! With a file name, the program creates this file, commits two transactions, and then ends
//! without closing the database. This looks like a crash.

use std::path::Path;
use std::sync::Arc;
use std::thread::{self, ScopedJoinHandle};
use std::time::{Duration, Instant};
use std::{env, fs, process};

use literust::format::header::PageSize;
use literust::pager::Pager;
use literust::{Database, Error, Result, VersionStore};

const THREADS: u64 = 8;
const TRANSFERS: u64 = 200;

fn main() -> Result<()> {
    if let Some(path) = env::args().nth(1) {
        return crash(Path::new(&path));
    }
    let dir = env::temp_dir().join(format!("literust-bank-{}", process::id()));
    fs::create_dir_all(&dir)?;
    let result = two_people(&dir.join("two.db")).and_then(|()| {
        println!("\n\n{THREADS} threads, each makes {TRANSFERS} transfers of 1 coin\n");
        println!("accounts   transfers   conflicts   coins before   coins after     time");
        [2, 10, 100, 10_000]
            .into_iter()
            .try_for_each(|accounts| many_threads(&dir.join(format!("{accounts}.db")), accounts))
    });
    fs::remove_dir_all(&dir)?;
    result
}

fn create_accounts(path: &Path, count: u64) -> Result<()> {
    let rows: Vec<String> = (1..=count).map(|id| format!("({id}, 100)")).collect();
    let mut db = Database::new(Pager::create_file(path, PageSize::DEFAULT)?)?;
    db.execute("CREATE TABLE accounts(id INTEGER PRIMARY KEY, coins INT)")?;
    db.execute(&format!("INSERT INTO accounts VALUES {}", rows.join(", ")))?;
    Ok(())
}

fn crash(path: &Path) -> Result<()> {
    create_accounts(path, 3)?;
    let mut db = Database::open_shared(path, &Arc::default())?;
    db.execute("UPDATE accounts SET coins = 95 WHERE id = 1")?;
    db.execute(
        "BEGIN CONCURRENT;
         DELETE FROM accounts WHERE id = 2;
         INSERT INTO accounts VALUES (4, 200);
         COMMIT",
    )?;
    println!("Two transactions are in {}-log", path.display());
    process::exit(1) // `db` is still open
}

fn two_people(path: &Path) -> Result<()> {
    create_accounts(path, 2)?;
    let store = Arc::new(VersionStore::default());
    let mut ada = Database::open_shared(path, &store)?;
    let mut linus = Database::open_shared(path, &store)?;

    for row_of_linus in [2, 1] {
        println!(
            "\nAda changes account 1, and Linus changes account {row_of_linus}\n\n{:<58} Ada sees   Linus sees",
            ""
        );
        let of_linus = format!("UPDATE accounts SET coins = coins + 5 WHERE id = {row_of_linus}");
        let steps = [
            ("Ada", "BEGIN CONCURRENT"),
            ("Linus", "BEGIN CONCURRENT"),
            ("Ada", "UPDATE accounts SET coins = coins - 5 WHERE id = 1"),
            ("Linus", &of_linus),
            ("Ada", "COMMIT"),
            ("Linus", "COMMIT"),
        ];
        for (name, sql) in steps {
            let db = if name == "Ada" { &mut ada } else { &mut linus };
            let result = db.execute(sql);
            println!(
                "{name:<6} {sql:<51} {:<10} {}",
                coins(&ada)?,
                coins(&linus)?
            );
            if let Err(error) = result {
                println!("       error: {error}");
            }
        }
    }
    Ok(())
}

/// Returns the coins of all accounts, such as `95 105`.
fn coins(db: &Database) -> Result<String> {
    let mut coins = Vec::new();
    for row in db.query("SELECT coins FROM accounts")? {
        coins.push(row?[0].to_string());
    }
    Ok(coins.join(" "))
}

fn many_threads(path: &Path, accounts: u64) -> Result<()> {
    create_accounts(path, accounts)?;
    let store = Arc::new(VersionStore::default());
    let db = Database::open_shared(path, &store)?;
    let before = sum(&db)?;
    let start = Instant::now();
    let conflicts: Result<Vec<u64>> = thread::scope(|scope| {
        let work = |thread| {
            let store = &store;
            move || transfer(&mut Database::open_shared(path, store)?, accounts, thread)
        };
        let threads: Vec<_> = (1..=THREADS).map(|i| scope.spawn(work(i))).collect();
        let results = threads.into_iter().map(ScopedJoinHandle::join);
        results
            .map(|result| result.expect("no thread panics"))
            .collect()
    });
    let time: Duration = start.elapsed();
    println!(
        "{accounts:>8} {:>11} {:>11} {before:>14} {:>13} {:>5} ms",
        THREADS * TRANSFERS,
        conflicts?.iter().sum::<u64>(),
        sum(&db)?,
        time.as_millis()
    );
    Ok(())
}

fn sum(db: &Database) -> Result<String> {
    let mut rows = db.query("SELECT sum(coins) FROM accounts")?;
    let row = rows.next().expect("a sum always has one row")?;
    Ok(row[0].to_string())
}

/// Moves coins between random accounts, and returns how often it had to start again.
fn transfer(db: &mut Database, accounts: u64, seed: u64) -> Result<u64> {
    let mut random = seed;
    let mut account = || {
        // An LCG is good enough to choose accounts.
        random = random
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (random >> 33) % accounts + 1
    };
    let mut conflicts = 0;
    for _ in 0..TRANSFERS {
        let sql = format!(
            "BEGIN CONCURRENT;
             UPDATE accounts SET coins = coins - 1 WHERE id = {};
             UPDATE accounts SET coins = coins + 1 WHERE id = {};
             COMMIT",
            account(),
            account(),
        );
        // This loop is the price of transactions that never wait for each other.
        while let Err(error) = db.execute(&sql) {
            let Error::Conflict = error else {
                return Err(error);
            };
            conflicts += 1;
        }
    }
    Ok(conflicts)
}
