//! Runs three queries at the same time on one thread, and shows in which order the disk works.
//!
//! ```console
//! cargo run --example scans
//! cargo run --example scans 7
//! ```
//!
//! The number is the seed of the simulated disk. The same number always gives the same output.

use std::env;
use std::task::Poll;
use std::time::Duration;

use literust::format::header::PageSize;
use literust::io::{MemoryDisk, SimulatedDisk};
use literust::pager::Pager;
use literust::{Database, Result};

const TABLES: [&str; 3] = ["ants", "bees", "cats"];

fn main() -> Result<()> {
    let seed = env::args().nth(1).and_then(|seed| seed.parse().ok());
    let seed = seed.unwrap_or(1);
    let files = create_tables()?;

    println!("Seed {seed}. Each query counts the rows of a table with 150 rows.\n");
    println!(
        "   time   page   rows that each query has seen: {}",
        TABLES.join(", ")
    );
    let together = at_the_same_time(&SimulatedDisk::new(Box::new(files.clone()), seed))?;
    let alone = one_after_the_other(&SimulatedDisk::new(Box::new(files), seed))?;
    println!("\nAt the same time:    {:>5} µs", together.as_micros());
    println!("One after the other: {:>5} µs", alone.as_micros());
    Ok(())
}

fn create_tables() -> Result<MemoryDisk> {
    let files = MemoryDisk::default();
    let page_size = PageSize::new(512).expect("512 is a page size");
    let mut db = Database::new(Pager::create(Box::new(files.clone()), page_size)?)?;
    for table in TABLES {
        db.execute(&format!(
            "CREATE TABLE {table}(id INTEGER PRIMARY KEY, note TEXT)"
        ))?;
        let rows: Vec<String> = (1..=150)
            .map(|id| format!("({id}, 'number {id} of the {table}')"))
            .collect();
        db.execute(&format!("INSERT INTO {table} VALUES {}", rows.join(", ")))?;
    }
    drop(db); // moves all pages into the database file
    Ok(files)
}

fn open(disk: &SimulatedDisk) -> Result<Database> {
    Database::new(Pager::new(Box::new(disk.clone()))?)
}

fn at_the_same_time(disk: &SimulatedDisk) -> Result<Duration> {
    let db = open(disk)?;
    let mut queries = Vec::new();
    for table in TABLES {
        queries.push(db.query(&format!("SELECT id FROM {table}"))?);
    }
    let mut seen = [0; TABLES.len()];
    let mut finished = [false; TABLES.len()];
    loop {
        for (i, rows) in queries.iter_mut().enumerate() {
            while !finished[i] {
                match rows.poll_next() {
                    Poll::Ready(Some(row)) => seen[i] += row.map(|_| 1)?,
                    Poll::Ready(None) => finished[i] = true,
                    Poll::Pending => break, // the other queries can work now
                }
            }
        }
        let read = disk
            .events()
            .pop()
            .expect("the database has read its header");
        let (time, page) = (read.time.as_micros(), read.offset / 512 + 1);
        let [ants, bees, cats] = seen;
        println!("{time:>5} µs   {page:>4}   {ants:>6} {bees:>6} {cats:>6}");
        if finished.iter().all(|&finished| finished) {
            return Ok(disk.now());
        }
        db.wait();
    }
}

fn one_after_the_other(disk: &SimulatedDisk) -> Result<Duration> {
    let db = open(disk)?;
    for table in TABLES {
        for row in db.query(&format!("SELECT id FROM {table}"))? {
            row?;
        }
    }
    Ok(disk.now())
}
