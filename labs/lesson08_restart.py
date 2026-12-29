"""Lesson 8. When does SQLite write over old frames of the log?

This lab uses real SQLite, and shows the fruit in each frame of the log after each step. A frame in
brackets belongs to an older log, so nobody reads it any more.

Run it with: python labs/lesson08_restart.py
"""

import os
import re
import sqlite3
import struct
import tempfile

LOG_HEADER, FRAME_HEADER = 32, 24


def show(event, path):
    with open(path + "-wal", "rb") as file:
        log = file.read()
    page_size, salt = struct.unpack(">I", log[8:12])[0], log[16:24]
    frames = []
    for start in range(LOG_HEADER, len(log), FRAME_HEADER + page_size):
        page = log[start + FRAME_HEADER : start + FRAME_HEADER + page_size]
        fruit = re.search(rb"fruit: (\w+)", page)[1].decode()
        is_old = log[start + 8 : start + 16] != salt
        frames.append(f"[{fruit}]" if is_old else fruit)
    print(f"{event:<30}{'  '.join(frames)}")


def main():
    with tempfile.TemporaryDirectory() as directory:
        path = os.path.join(directory, "restart.db")
        writer = sqlite3.connect(path, isolation_level=None)
        writer.execute("PRAGMA journal_mode = WAL")
        writer.execute("CREATE TABLE t(a)")
        writer.execute("INSERT INTO t VALUES ('fruit: none')")
        writer.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        reader = sqlite3.connect(path, isolation_level=None)

        def change(fruit):
            writer.execute("UPDATE t SET a = ?", (f"fruit: {fruit}",))
            show(f"writer: {fruit}", path)

        change("apple")
        change("banana")
        reader.execute("BEGIN")
        reader.execute("SELECT * FROM t").fetchall()
        show("reader: BEGIN", path)
        writer.execute("PRAGMA wal_checkpoint").fetchall()
        show("writer: checkpoint", path)
        change("cherry")
        reader.execute("COMMIT")
        show("reader: COMMIT", path)
        writer.execute("PRAGMA wal_checkpoint").fetchall()
        show("writer: checkpoint", path)
        change("date")
        change("elderberry")
        writer.close()
        reader.close()


if __name__ == "__main__":
    main()
