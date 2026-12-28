"""Lesson 12b. When may SQLite delete the log?

This lab uses real SQLite, and reads the change counter in both files after each step. As long as
the counter in the database is older than the one in the log, the log is still needed.

Run it with: python labs/lesson12b_counter.py
"""

import os
import sqlite3
import struct
import tempfile

LOG_HEADER, FRAME_HEADER = 32, 24


def counter_in_database(path):
    with open(path, "rb") as file:
        return struct.unpack(">I", file.read(28)[24:])[0]


def counter_in_log(path):
    """Returns the counter of the newest page 1 in the log, or None."""
    if not os.path.exists(path):
        return None
    with open(path, "rb") as file:
        log = file.read()
    if len(log) < LOG_HEADER:
        return None
    page_size = struct.unpack(">I", log[8:12])[0]
    salt, counter = log[16:24], None
    for start in range(LOG_HEADER, len(log), FRAME_HEADER + page_size):
        page = struct.unpack(">I", log[start : start + 4])[0]
        if log[start + 8 : start + 16] != salt:
            break  # a frame of an older log
        if page == 1:
            data = start + FRAME_HEADER
            counter = struct.unpack(">I", log[data + 24 : data + 28])[0]
    return counter


def show(event, path):
    database, log = counter_in_database(path), counter_in_log(path + "-wal")
    if not os.path.exists(path + "-wal"):
        state = "deleted"
    elif log is None:
        state = "empty"
    elif log > database:
        state = "still needed"
    else:
        state = "can go at any time"
    print(f"{event:<34}{database:>8}{log or '-':>6}   {state}")


def main():
    with tempfile.TemporaryDirectory() as directory:
        path = os.path.join(directory, "counter.db")
        first = sqlite3.connect(path, isolation_level=None)
        first.execute("PRAGMA journal_mode = WAL")
        first.execute("CREATE TABLE t(a)")
        print(f"{'':<34}{'database':>8}{'log':>6}   the log is")
        show("first: CREATE TABLE", path)

        second = sqlite3.connect(path, isolation_level=None)
        second.execute("CREATE TABLE u(a)")
        show("second: CREATE TABLE", path)
        second.execute("PRAGMA wal_checkpoint(PASSIVE)")
        show("second: checkpoint", path)
        first.execute("CREATE TABLE v(a)")
        show("first: CREATE TABLE", path)
        second.close()
        show("second closes", path)
        first.close()
        show("first closes", path)

        third = sqlite3.connect(path, isolation_level=None)
        third.execute("SELECT * FROM t").fetchall()
        show("third: SELECT", path)
        third.close()
        show("third closes", path)


if __name__ == "__main__":
    main()
