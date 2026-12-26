"""Lab for lesson 11: many scans on one thread, with a clock that is only a number."""

import heapq
import random

PAGES = 20  # for each table
SEED = 1


class Disk:
    """Finishes each read after a random time between 50 and 150 µs."""

    def __init__(self, seed):
        self.random = random.Random(seed)
        self.now = 0
        self.running = []  # a heap with the end and the page of each read
        self.finished = set()

    def start_read(self, page):
        heapq.heappush(self.running, (self.now + self.random.randint(50, 150), page))

    def wait(self):
        """Move the clock to the end of the next read."""
        self.now, page = heapq.heappop(self.running)
        self.finished.add(page)


class Scan:
    """A state machine: `self.page` and `self.is_waiting` are everything that it remembers."""

    def __init__(self, table):
        self.table = table
        self.page = 0
        self.is_waiting = False

    def poll(self, disk):
        """Go on as far as possible. Return True at the end, and False if a page is missing."""
        while self.page < PAGES:
            page = (self.table, self.page)
            if not self.is_waiting:
                disk.start_read(page)
                self.is_waiting = True
            if page not in disk.finished:
                return False
            self.is_waiting = False
            self.page += 1
        return True


def scan(table, disk):
    """The same scan as a generator. Python remembers the place at each `yield` for us."""
    for number in range(PAGES):
        page = (table, number)
        disk.start_read(page)
        while page not in disk.finished:
            yield


class GeneratorScan:
    def __init__(self, table):
        self.table = table
        self.generator = None

    def poll(self, disk):
        self.generator = self.generator or scan(self.table, disk)
        return next(self.generator, "the end") == "the end"


def run(kind, tables, disk):
    """The scheduler: ask each scan, and wait only when all of them wait."""
    scans = [kind(table) for table in tables]
    while True:
        scans = [scan for scan in scans if not scan.poll(disk)]
        if not scans:
            return disk.now
        disk.wait()


print(f"time in microseconds for tables with {PAGES} pages")
print("scans   one after the other   at the same time   with generators")
for count in [1, 2, 4, 8, 16]:
    disk = Disk(SEED)
    for table in range(count):
        alone = run(Scan, [table], disk)
    together = run(Scan, range(count), Disk(SEED))
    generators = run(GeneratorScan, range(count), Disk(SEED))
    print(f"{count:>5}   {alone:>19}   {together:>16}   {generators:>15}")
