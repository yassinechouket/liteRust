"""Lab for lesson 0: create a small SQLite database, then look inside it."""

import sqlite3
import struct
from pathlib import Path

DB = Path(__file__).with_name("peek.db")
ROWS = [(1, "ada", 36), (2, "linus", 55), (3, "grace", 85)]
QUERIES = [
    "SELECT name FROM users WHERE age > 50",
    "SELECT name FROM users WHERE id = 2",
]


def create_database():
    DB.unlink(missing_ok=True)
    conn = sqlite3.connect(DB)
    conn.execute("CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT, age INTEGER)")
    conn.executemany("INSERT INTO users VALUES (?, ?, ?)", ROWS)
    conn.commit()
    return conn


def show_bytecode(conn, sql):
    print(f"\n{sql}")
    for addr, opcode, p1, p2, p3, *_ in conn.execute(f"EXPLAIN {sql}"):
        print(f"  {addr:<4}{opcode:<13}{p1:>4}{p2:>4}{p3:>4}")


def decode_row(cell):
    """Decode one row. Every varint in this small table fits in one byte."""
    rowid, header_size = cell[1], cell[2]
    serial_types = cell[3 : 2 + header_size]
    body = 2 + header_size
    values = []
    for serial in serial_types:
        if serial == 0:
            values.append(rowid)  # the INTEGER PRIMARY KEY lives in the rowid
        elif serial == 1:
            values.append(cell[body])
            body += 1
        else:
            size = (serial - 13) // 2
            values.append(cell[body : body + size].decode())
            body += size
    return tuple(values)


def show_file():
    data = DB.read_bytes()
    (page_size,) = struct.unpack(">H", data[16:18])
    print(f"\nFile: {len(data)} bytes, {len(data) // page_size} pages of {page_size}")
    print(f"Magic: {data[:16]}")

    page = data[page_size : 2 * page_size]
    kind, _, cells, content_start, _ = struct.unpack(">BHHHB", page[:8])
    offsets = struct.unpack(f">{cells}H", page[8 : 8 + 2 * cells])
    print(f"Page 2: kind={kind:#04x} cells={cells} content_start={content_start}")
    print(f"  header   {page[:8].hex(' ')}")
    print(f"  offsets  {page[8 : 8 + 2 * cells].hex(' ')}")

    decoded = []
    for offset in offsets:
        cell = page[offset : offset + 2 + page[offset]]
        decoded.append(decode_row(cell))
        print(f"  at {offset}  {cell.hex(' '):<36} {decoded[-1]}")
    return decoded


def main():
    print(f"SQLite {sqlite3.sqlite_version}")
    conn = create_database()
    for sql in QUERIES:
        show_bytecode(conn, sql)
    conn.close()

    assert show_file() == ROWS, "the decoded bytes do not match the inserted rows"
    print("\nOK: the rows decoded from raw bytes match the rows we inserted")


if __name__ == "__main__":
    main()
