"""Lesson 9b: count the work of one scan, with two ways to read a row.

Usage: python labs/lesson09b_lazy.py labs/people.db

The query is SELECT note FROM people WHERE name = 'person 04242', without an index.
Make the database with labs/lesson09_people.py, and do not add an index to it.
"""

import sys

NAME, NOTE = 1, 3  # the positions of the columns


def varint(data, at):
    value = 0
    for i in range(9):
        byte = data[at + i]
        if i == 8:
            return value << 8 | byte, at + 9
        value = value << 7 | byte & 0x7F
        if byte < 0x80:
            return value, at + i + 1


def content_len(code):
    return (code - 12) // 2 if code >= 12 else [0, 1, 2, 3, 4, 6, 8, 8, 0, 0][code]


def fields(page, at):
    """Return (type, start, length) for each value of the record at `at`."""
    header_len, position = varint(page, at)
    start = at + header_len
    found = []
    while position < at + header_len:
        code, position = varint(page, position)
        found.append((code, start, content_len(code)))
        start += content_len(code)
    return found


def leaf_records(data):
    """Return each table page with the starts of its records."""
    page_size = int.from_bytes(data[16:18], "big")
    for start in range(page_size, len(data), page_size):  # page 1 is the schema
        page = data[start : start + page_size]
        if page[0] != 0x0D:
            continue  # not a leaf of a table
        for cell in range(int.from_bytes(page[3:5], "big")):
            at = int.from_bytes(page[8 + 2 * cell : 10 + 2 * cell], "big")
            _, at = varint(page, at)  # the length of the record
            _, at = varint(page, at)  # the rowid
            yield page, at


with open(sys.argv[1], "rb") as file:
    data = file.read()

wanted = b"person 04242"
rows = found = 0
eager = {"values decoded": 0, "bytes copied": 0, "texts allocated": 0}
lazy = dict(eager)

for page, at in leaf_records(data):
    rows += 1
    row = fields(page, at)

    # The old way: copy the record, and then make a value from every field.
    end = row[-1][1] + row[-1][2]
    texts = [length for code, _, length in row if code >= 12]
    eager["values decoded"] += len(row)
    eager["bytes copied"] += end - at + sum(texts)
    eager["texts allocated"] += 1 + len(texts)  # the copy of the record is one more

    # The new way: decode the name in its page, and the note only if the name is right.
    _, start, length = row[NAME]
    lazy["values decoded"] += 1
    lazy["bytes copied"] += length
    if page[start : start + length] == wanted:
        found += 1
        lazy["values decoded"] += 1
        lazy["bytes copied"] += row[NOTE][2]
        lazy["texts allocated"] += 1
lazy["texts allocated"] += 1  # the register of the name keeps its memory for all rows

print(f"{rows:,} rows, {found} found\n")
print(f"{'':18}{'whole rows':>12}{'on request':>12}")
for name in eager:
    print(f"{name:18}{eager[name]:>12,}{lazy[name]:>12,}")
