"""Lab for lesson 8: read a write-ahead log as a database does after a crash."""

import shutil
import sqlite3
import struct
import sys
from pathlib import Path

LABS = Path(__file__).parent
PATH = LABS / "wal.db"
COPY = LABS / "wal-copy.db"
PAGE_SIZE = 512
FRAME_SIZE = 24 + PAGE_SIZE


def wal(path):
    return path.with_name(path.name + "-wal")


def add_checksum(sums, data):
    """Adds bytes to two sums. Each sum also contains the other one, so the order matters."""
    a, b = sums
    # The lowest bit of the first number in the log says how to read these numbers.
    for x, y in struct.iter_unpack("<II", data):
        a = (a + x + b) % 2**32
        b = (b + y + a) % 2**32
    return a, b


def recover(log):
    """Goes through the log from the start, and returns the newest frame of each page."""
    magic, _, page_size, _, salt, *stored = struct.unpack(">IIII8sII", log[:32])
    assert magic == 0x377F0682 and page_size == PAGE_SIZE
    sums = add_checksum((0, 0), log[:24])
    assert list(sums) == stored
    index = {}
    waiting = {}  # the frames of a transaction whose end we have not seen yet
    for number, at in enumerate(range(32, len(log), FRAME_SIZE), 1):
        frame = log[at : at + FRAME_SIZE]
        if len(frame) < FRAME_SIZE:
            print(f"  frame {number}: cut")
            break
        page, commit, frame_salt, *stored = struct.unpack(">II8sII", frame[:24])
        sums = add_checksum(add_checksum(sums, frame[:8]), frame[24:])
        if frame_salt != salt or list(sums) != stored:
            print(f"  frame {number}: not valid, so the log ends before it")
            break
        waiting[page] = number
        end = f", commit with {commit} pages" if commit else ""
        print(f"  frame {number}: page {page}{end}")
        if commit:
            index.update(waiting)
            waiting = {}
    print(f"  forgotten: {sorted(waiting.values())}, index: {dict(sorted(index.items()))}")


def ask_sqlite(log):
    """Gives SQLite the database and this log, as if the computer had just started."""
    shutil.copy(PATH, COPY)
    wal(COPY).write_bytes(log)
    db = sqlite3.connect(COPY)
    rows = [name for (name,) in db.execute("SELECT name FROM fruits")]
    db.close()
    print(f"  SQLite sees {rows}\n")


PATH.unlink(missing_ok=True)
db = sqlite3.connect(PATH, isolation_level=None)
db.execute(f"PRAGMA page_size = {PAGE_SIZE}")
db.execute("PRAGMA journal_mode = WAL")
db.execute("CREATE TABLE fruits(name)")
db.execute("PRAGMA wal_checkpoint(TRUNCATE)")
db.execute("INSERT INTO fruits VALUES ('apple')")
db.execute("CREATE TABLE colors(name)")
db.execute("INSERT INTO fruits VALUES ('banana')")
log = wal(PATH).read_bytes()

print("the whole log:")
recover(log)
ask_sqlite(log)

broken = int(sys.argv[1]) if len(sys.argv) > 1 else 3
place = 32 + (broken - 1) * FRAME_SIZE + 300
print(f"one wrong bit in frame {broken}:")
damaged = bytearray(log)
damaged[place] ^= 1
recover(damaged)
ask_sqlite(damaged)

print("the last 100 bytes are missing:")
recover(log[:-100])
ask_sqlite(log[:-100])

db.close()
for path in (PATH, COPY):
    path.unlink()
