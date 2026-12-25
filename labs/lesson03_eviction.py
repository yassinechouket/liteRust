"""Lab for lesson 3: compare three rules for which page has to leave a full cache."""

import random
from collections import OrderedDict

CACHE_PAGES = 100


class Fifo:
    """The oldest page leaves, even if it is in use all the time."""

    def __init__(self):
        self.pages = OrderedDict()

    def use(self, page):
        hit = page in self.pages
        if not hit:
            if len(self.pages) == CACHE_PAGES:
                self.pages.popitem(last=False)
            self.pages[page] = None
        return hit


class Lru(Fifo):
    """The page that was not used for the longest time leaves."""

    def use(self, page):
        hit = super().use(page)
        self.pages.move_to_end(page)
        return hit


class Sieve:
    """The hand takes the first page without a mark, and removes marks on its way."""

    def __init__(self):
        self.queue = []  # from the oldest page to the newest
        self.marks = {}
        self.hand = 0

    def use(self, page):
        if page in self.marks:
            self.marks[page] = True
            return True
        if len(self.queue) == CACHE_PAGES:
            self.evict()
        self.queue.append(page)
        self.marks[page] = False
        return False

    def evict(self):
        while True:
            page = self.queue[self.hand]
            if not self.marks[page]:
                del self.marks[page]
                del self.queue[self.hand]
                self.hand %= len(self.queue)
                return
            self.marks[page] = False
            self.hand = (self.hand + 1) % len(self.queue)


def searches(count):
    """Most searches want one of a few popular pages."""
    return [int(random.paretovariate(0.6)) % 5000 for _ in range(count)]


def scans(count):
    """Between the searches, a report reads a part of a large table once."""
    pages = []
    for start in range(count // 1000):
        pages += searches(700)
        pages += range(10_000 + 300 * start, 10_300 + 300 * start)
    return pages


for name, workload in [("searches only", searches), ("searches and scans", scans)]:
    random.seed(3)
    pages = workload(200_000)
    print(name)
    for cache in [Fifo(), Lru(), Sieve()]:
        hits = sum(cache.use(page) for page in pages)
        print(f"  {type(cache).__name__:<6}{hits / len(pages):>6.1%} of the pages were in the cache")
