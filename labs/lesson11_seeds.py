"""Lab for lesson 11: a bug that only some orders of events show, and a seed that repeats it."""

import random
from collections import deque

ROWS = ["Ada", "Bob", "Eve", "Kim", "Max", "Zoe"]


class Disk:
    """Has some pages in memory. The others are there after the next call of `wait`."""

    def __init__(self, seed, percent_in_memory):
        random_numbers = random.Random(seed)
        pages = range(len(ROWS))
        self.memory = {page for page in pages if random_numbers.randrange(100) < percent_in_memory}
        self.running = deque()
        self.log = []

    def poll_page(self, page):
        """Return the row on a page, or None if the disk must read it first."""
        if page in self.memory:
            self.log.append(f"page {page} is here")
            return ROWS[page]
        self.log.append(f"page {page} is missing, wait")
        self.running.append(page)
        return None

    def wait(self):
        self.memory.add(self.running.popleft())


class Scan:
    """Has a bug: it moves to the next page before it knows whether it must wait."""

    def __init__(self):
        self.page = -1

    def poll_next(self, disk):
        """Return "wait", or the next row, or None at the end."""
        if self.page + 1 == len(ROWS):
            return None
        self.page += 1
        row = disk.poll_page(self.page)
        return "wait" if row is None else row


def simulate(seed, percent_in_memory):
    """Return the rows that the scan finds, and what has happened."""
    disk, scan, rows = Disk(seed, percent_in_memory), Scan(), []
    while (row := scan.poll_next(disk)) is not None:
        if row == "wait":
            disk.wait()
        else:
            rows.append(row)
    return rows, disk.log


def first_wrong_seed(percent_in_memory):
    """Try seeds from 1 to 1000, and return the first one with a wrong result."""
    for seed in range(1, 1001):
        if simulate(seed, percent_in_memory)[0] != ROWS:
            return seed
    return None


print("pages in memory   first seed that finds the bug")
for percent in [100, 99, 95, 50]:
    print(f"{percent:>14}%   {first_wrong_seed(percent) or 'none of 1000'}")

seed = first_wrong_seed(95)
rows, log = simulate(seed, 95)
print(f"\nseed {seed}, with 95% of the pages in memory:")
for line in log:
    print("  " + line)
print("  rows:   ", ", ".join(rows))
print("  correct:", ", ".join(ROWS))
print("  the second run is the same:", simulate(seed, 95) == (rows, log))
