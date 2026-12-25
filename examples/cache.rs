//! Shows how the size of the page cache changes the number of reads from the file.
//!
//! ```console
//! python labs/lesson02_tree.py
//! cargo run --release --example cache
//! ```

use std::path::Path;
use std::time::Instant;

use literust::btree::TableCursor;
use literust::pager::Pager;
use literust::{Database, Result};

const PATH: &str = "labs/tree.db";
const SEARCHES: u32 = 100_000;
const USERS: u64 = 1_000_000;

fn main() -> Result<()> {
    let root = Database::open(PATH)?.table("users")?.root();

    println!("cache pages   found in cache   read from file   time");
    for cache_pages in [1, 4, 20, 100, 500, 2000, 8000] {
        let mut pager = Pager::open(Path::new(PATH))?;
        pager.set_cache_pages(cache_pages);

        let start = Instant::now();
        let mut cursor = TableCursor::new(&pager, root);
        let mut random = 1_u64;
        for _ in 0..SEARCHES {
            // A simple random number generator (xorshift). It gives the same rowids each time.
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            let rowid = random % USERS + 1;
            cursor.seek(rowid.cast_signed())?;
        }

        let stats = pager.cache_stats();
        let percent = 100 * stats.hits / (stats.hits + stats.misses);
        println!(
            "{cache_pages:>11}   {percent:>13}%   {:>14}   {:.2?}",
            stats.misses,
            start.elapsed()
        );
    }
    Ok(())
}
