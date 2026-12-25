//! Keeps pages in memory, and decides which page has to leave.
//!
//! The algorithm is SIEVE. The pages stand in a queue in the order in which they came in.
//! A hand moves from the oldest page to the newest one, and then starts again:
//!
//! ```text
//! oldest                          newest
//!   A*     B      C*     D      E
//!          ^ hand                             * = used since the hand was here
//! ```
//!
//! The hand spares a page with a mark, but removes the mark. It evicts the first page
//! without one. Here that is B, and the hand then points to C.

use std::collections::{BTreeMap, HashMap};
use std::mem;
use std::rc::Rc;

use crate::format::page::PageNo;
use crate::pager::Page;

#[derive(Debug)]
pub(super) struct PageCache {
    /// The largest number of unchanged pages.
    capacity: usize,
    /// Pages that are equal to the file. Any of them may leave.
    unchanged: HashMap<PageNo, Entry>,
    /// The unchanged pages, from the oldest to the newest.
    queue: Vec<PageNo>,
    /// The position in the queue that the next eviction looks at first.
    hand: usize,
    /// Pages that differ from the file. They are not in the queue, so that an eviction
    /// can never lose a change.
    changed: BTreeMap<PageNo, Page>,
    /// What `changed` had before the current statement, for the pages that this statement
    /// changes. `None` as a page means that it was not in `changed`.
    old: Option<BTreeMap<PageNo, Option<Page>>>,
}

#[derive(Debug)]
struct Entry {
    page: Page,
    /// The page was used after it came in, or since the hand last passed it.
    used: bool,
}

impl PageCache {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            unchanged: HashMap::new(),
            queue: Vec::new(),
            hand: 0,
            changed: BTreeMap::new(),
            old: None,
        }
    }

    pub(super) fn get(&mut self, number: PageNo) -> Option<Page> {
        if let Some(page) = self.changed.get(&number) {
            return Some(Rc::clone(page));
        }
        let entry = self.unchanged.get_mut(&number)?;
        entry.used = true;
        Some(Rc::clone(&entry.page))
    }

    /// Adds a page that is equal to the file.
    pub(super) fn insert(&mut self, number: PageNo, page: Page) {
        while !self.queue.is_empty() && self.queue.len() >= self.capacity {
            self.evict_one();
        }
        self.unchanged.insert(number, Entry { page, used: false });
        self.queue.push(number);
    }

    /// Returns the bytes of a page, which now counts as changed.
    ///
    /// `page` is the current content. Somebody else may still read it. They keep the old
    /// bytes, and we change a copy.
    pub(super) fn change(&mut self, number: PageNo, page: Page) -> &mut [u8] {
        self.remove_unchanged(number);
        self.keep_old_page(number);
        // If `old` also has this page, `make_mut` changes a copy.
        Rc::make_mut(self.changed.entry(number).or_insert(page))
    }

    /// Forgets a page and all changes to it.
    pub(super) fn remove(&mut self, number: PageNo) {
        self.remove_unchanged(number);
        self.keep_old_page(number);
        self.changed.remove(&number);
    }

    /// Forgets all pages.
    pub(super) fn clear(&mut self) {
        *self = Self::new(self.capacity);
    }

    /// From now on, keeps the old version of each page that changes.
    pub(super) fn keep_old_pages(&mut self) {
        self.old = Some(BTreeMap::new());
    }

    fn keep_old_page(&mut self, number: PageNo) {
        if let Some(old) = &mut self.old {
            let page = self.changed.get(&number);
            old.entry(number).or_insert_with(|| page.cloned());
        }
    }

    /// Accepts all changes since [`keep_old_pages`](Self::keep_old_pages).
    pub(super) fn drop_old_pages(&mut self) {
        self.old = None;
    }

    /// Undoes all changes since [`keep_old_pages`](Self::keep_old_pages).
    pub(super) fn restore_old_pages(&mut self) {
        for (number, page) in self.old.take().unwrap_or_default() {
            // The cache has no copy of a changed page, so the next read is right in both cases.
            match page {
                Some(page) => self.changed.insert(number, page),
                None => self.changed.remove(&number),
            };
        }
    }

    fn remove_unchanged(&mut self, number: PageNo) {
        if !self.unchanged.contains_key(&number) {
            return;
        }
        let position = self.queue.iter().position(|&queued| queued == number);
        self.remove_at(position.expect("every unchanged page is in the queue"));
    }

    /// Removes an unchanged page. The hand stays on its page, or moves to the next one.
    fn remove_at(&mut self, position: usize) {
        let number = self.queue.remove(position);
        self.unchanged.remove(&number);
        if position < self.hand {
            self.hand -= 1;
        }
        // This cannot wait. A new page may come in, and it would be under the hand.
        if self.hand == self.queue.len() {
            self.hand = 0;
        }
    }

    /// Returns the changed pages, sorted by page number.
    pub(super) fn changed(&self) -> &BTreeMap<PageNo, Page> {
        &self.changed
    }

    /// Records that the file now has all changes.
    pub(super) fn mark_unchanged(&mut self) {
        for (number, page) in mem::take(&mut self.changed) {
            self.insert(number, page);
        }
    }

    /// Forgets all changed pages, so that the next read gets them from the file.
    pub(super) fn forget_changes(&mut self) {
        self.old = None;
        self.changed.clear();
    }

    pub(super) fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity;
    }

    /// Evicts one unchanged page. There must be at least one.
    fn evict_one(&mut self) {
        // The loop ends, because the hand finds no marks in its second round.
        loop {
            let number = self.queue[self.hand];
            let entry = self.unchanged.get_mut(&number);
            let entry = entry.expect("every page in the queue is unchanged");
            if !mem::take(&mut entry.used) {
                self.remove_at(self.hand);
                return;
            }
            self.hand = (self.hand + 1) % self.queue.len();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(number: u32) -> PageNo {
        PageNo::new(number).unwrap()
    }

    /// Uses pages in this order and returns the numbers of the pages that were not cached.
    fn misses(cache: &mut PageCache, uses: impl IntoIterator<Item = u32>) -> Vec<u32> {
        let mut misses = Vec::new();
        for page in uses {
            if cache.get(number(page)).is_none() {
                cache.insert(number(page), Rc::new([0; 1]));
                misses.push(page);
            }
        }
        misses
    }

    #[test]
    fn the_hand_spares_a_used_page_once() {
        let mut cache = PageCache::new(5);
        misses(&mut cache, [1, 2, 3, 4, 5, 1, 3]);
        // The hand spares 1, evicts 2, and stays on 3.
        assert_eq!(misses(&mut cache, [6]), [6]);
        assert_eq!(cache.queue, [1, 3, 4, 5, 6].map(number));
        // It spares 3 and evicts 4. Page 1 has no mark now, but the hand is past it.
        assert_eq!(misses(&mut cache, [7]), [7]);
        assert_eq!(cache.queue, [1, 3, 5, 6, 7].map(number));
        // It evicts 5, 6, 7, and 8, and stays behind 1 and 3.
        assert_eq!(misses(&mut cache, [8, 9, 10, 11]), [8, 9, 10, 11]);
        assert_eq!(cache.queue, [1, 3, 9, 10, 11].map(number));
        // It spares 9, 10, and 11, and starts again at 1, which lost its mark long ago.
        assert_eq!(misses(&mut cache, [9, 10, 11, 12]), [12]);
        assert_eq!(cache.queue, [3, 9, 10, 11, 12].map(number));
    }

    #[test]
    fn the_hand_starts_again_after_the_newest_page() {
        let mut cache = PageCache::new(3);
        misses(&mut cache, [1, 2, 3, 1, 2]);
        // The hand spares 1 and 2, and evicts 3, the newest page. Then it is on 1.
        assert_eq!(misses(&mut cache, [4]), [4]);
        assert_eq!(cache.queue, [1, 2, 4].map(number));
        assert_eq!(misses(&mut cache, [5]), [5]);
        assert_eq!(cache.queue, [2, 4, 5].map(number));

        // The same must happen when the newest page leaves because of a change.
        let mut cache = PageCache::new(3);
        misses(&mut cache, [1, 2, 3, 1, 4, 3, 5]);
        assert_eq!(cache.queue, [1, 3, 5].map(number)); // the hand is on 5
        let page = cache.get(number(5)).unwrap();
        cache.change(number(5), page);
        misses(&mut cache, [6, 7]);
        assert_eq!(cache.queue, [3, 6, 7].map(number));
    }

    #[test]
    fn the_hand_stays_on_its_page_when_an_older_page_is_changed() {
        let mut cache = PageCache::new(5);
        misses(&mut cache, [1, 2, 3, 4, 5, 1, 3, 6, 7]);
        assert_eq!(cache.queue, [1, 3, 5, 6, 7].map(number)); // the hand is on 5
        let page = cache.get(number(1)).unwrap();
        cache.change(number(1), page);
        misses(&mut cache, [8, 9]);
        assert_eq!(cache.queue, [3, 6, 7, 8, 9].map(number));
    }

    #[test]
    fn a_scan_does_not_push_out_the_pages_in_use() {
        let mut cache = PageCache::new(10);
        misses(&mut cache, (1..=5).chain(1..=5));
        for start in [100, 200, 300] {
            misses(&mut cache, start..start + 50);
            assert_eq!(misses(&mut cache, 1..=5), []);
        }
    }

    #[test]
    fn a_reader_keeps_the_old_bytes() {
        let mut cache = PageCache::new(1);
        cache.insert(number(1), Rc::new([1, 1]));
        let old = cache.get(number(1)).unwrap();
        cache.change(number(1), Rc::clone(&old))[0] = 9;
        assert_eq!(*old, [1, 1]);
        assert_eq!(*cache.get(number(1)).unwrap(), [9, 1]);
    }
}
