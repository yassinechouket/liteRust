"""Lab for lesson 12: read the row log that a crash has left behind.

Usage: python labs/lesson12_rowlog.py crash.db
"""

import struct
import sys


def checksum(state, data):
    """The same checksum as in the page log of lesson 8, for numbers with the low byte first."""
    a, b = state
    words = struct.unpack(f"<{len(data) // 4}I", data)
    for x, y in zip(words[::2], words[1::2]):
        a = (a + x + b) & 0xFFFFFFFF
        b = (b + y + a) & 0xFFFFFFFF
    return a, b


def varint(data, at):
    number = 0
    for i in range(9):
        byte = data[at + i]
        if i == 8:
            return number << 8 | byte, at + 9
        number = number << 7 | byte & 0x7F
        if byte < 0x80:
            return number, at + i + 1


def part(data, at):
    length, at = varint(data, at)
    return data[at : at + length], at + length


def integers(record):
    """The values of a record that has only NULL and integers."""
    end, at = varint(record, 0)
    kinds, values = [], []
    while at < end:
        kind, at = varint(record, at)
        kinds.append(kind)
    for kind in kinds:
        length = {5: 6, 6: 8}.get(kind, kind if kind < 5 else 0)
        values.append({0: None, 9: 1}.get(kind, int.from_bytes(record[at : at + length], signed=True)))
        at += length
    return values


name = sys.argv[1]
with open(name, "rb") as file:
    header = file.read(100)
with open(name + "-wal", "rb") as file:
    pages = file.read()
with open(name + "-log", "rb") as file:
    log = file.read()

page_size = int.from_bytes(header[16:18])
print("mode in the header of the database file:", header[18])
for at in range(32, len(pages), 24 + page_size):
    if int.from_bytes(pages[at : at + 4]) == 1:
        print("mode in page 1 of the page log:", pages[at + 24 + 18])

print("the log starts with", log[:8].decode())
state = checksum((0, 0), log[:16])
assert state == struct.unpack(">2I", log[16:24])
at = 24
while at + 8 <= len(log):
    length = int.from_bytes(log[at : at + 8])
    end = at + (8 + length + 7) // 8 * 8
    state = checksum(state, log[at:end])
    if end + 8 > len(log) or state != struct.unpack(">2I", log[end : end + 8]):
        break
    print(f"transaction at byte {at}, {end + 8 - at} bytes")
    at, stop = at + 8, at + 8 + length
    while at < stop:
        tree, at = varint(log, at)
        is_deleted, at = varint(log, at)
        key, at = part(log, at)
        record, at = part(log, at)
        rowid = int.from_bytes(key) - (1 << 63)
        what = "deleted" if is_deleted else integers(record)
        print(f"  tree {tree}, row {rowid}: {what}")
    at = end + 8
