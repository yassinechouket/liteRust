"""Lab for lesson 3: delete a table with real SQLite, and look at the list of free pages."""

import sqlite3
import struct
from pathlib import Path

PATH = Path(__file__).with_name("free.db")
PAGE_SIZE = 4096


def u32(data, at):
    return struct.unpack_from(">I", data, at)[0]


def show(title):
    data = PATH.read_bytes()
    trunk = u32(data, 32)
    print(f"{title}: {len(data) // PAGE_SIZE} pages, {u32(data, 36)} of them are free")
    while trunk:
        start = (trunk - 1) * PAGE_SIZE
        count = u32(data, start + 4)
        leaves = [u32(data, start + 8 + 4 * i) for i in range(count)]
        print(f"  trunk page {trunk}, leaves {leaves}")
        trunk = u32(data, start)


PATH.unlink(missing_ok=True)
db = sqlite3.connect(PATH)
db.execute(f"PRAGMA page_size = {PAGE_SIZE}")
db.execute("CREATE TABLE kept(text)")
db.execute("CREATE TABLE gone(text)")
db.executemany("INSERT INTO gone VALUES (?)", [("x" * 3000,)] * 8)
db.commit()
show("8 large rows")

db.execute("DROP TABLE gone")
db.commit()
show("table deleted")

db.executemany("INSERT INTO kept VALUES (?)", [("y" * 3000,)] * 3)
db.commit()
show("3 new rows")
db.close()
