"""Lab for lesson 8: the change from lesson 7, stopped after each write, but now with a log."""

import sqlite3
import subprocess
from pathlib import Path

LABS = Path(__file__).parent
PATH = LABS / "crash.db"
STOPPED = LABS / "crash-stopped.db"
PAGE_SIZE = 512
FRAME_SIZE = 24 + PAGE_SIZE
ROWS = 40
CHANGE = "UPDATE fruits SET name = name || ', very ripe' WHERE rowid < 15;"


def side(path, ending):
    return path.with_name(path.name + ending)


def ask_sqlite(database, log):
    """Gives SQLite the files that a crash left behind, and lets it recover."""
    side(STOPPED, "-shm").unlink(missing_ok=True)
    STOPPED.write_bytes(database)
    side(STOPPED, "-wal").write_bytes(log)
    db = sqlite3.connect(STOPPED)
    rows = db.execute("SELECT count(*), sum(name LIKE '%ripe') FROM fruits").fetchone()
    check = db.execute("PRAGMA integrity_check").fetchone()[0]
    db.close()
    return f"{rows[0]} rows, {rows[1]} of them ripe, check: {check}"


def remove_files():
    for path in (PATH, STOPPED):
        for ending in ("", "-wal", "-shm"):
            side(path, ending).unlink(missing_ok=True)


remove_files()
db = sqlite3.connect(PATH)
db.execute(f"PRAGMA page_size = {PAGE_SIZE}")
db.execute("CREATE TABLE fruits(name)")
names = [(f"fruit number {i:02}",) for i in range(ROWS)]
db.executemany("INSERT INTO fruits VALUES (?)", names)
db.commit()
db.close()
before = PATH.read_bytes()

# The program must not end by itself, because it would then move the log into the database.
subprocess.run(["cargo", "build", "-q"], check=True, cwd=LABS.parent)
program = subprocess.Popen(
    ["cargo", "run", "-q", "--", str(PATH)],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    text=True,
    cwd=LABS.parent,
)
program.stdin.write(f"{CHANGE}\nSELECT 'saved';\n")
program.stdin.flush()
assert program.stdout.readline() == "saved\n"
log = side(PATH, "-wal").read_bytes()
frames = (len(log) - 32) // FRAME_SIZE
print(CHANGE)
print(f"the database file is unchanged: {PATH.read_bytes() == before}")

print("\nthe commit writes the log:")
print(f"  stopped after the header: {ask_sqlite(before, log[:32])}")
for count in range(1, frames + 1):
    end = 32 + count * FRAME_SIZE
    print(f"  stopped inside frame {count}:  {ask_sqlite(before, log[: end - 200])}")
    print(f"  stopped after frame {count}:   {ask_sqlite(before, log[:end])}")

program.communicate(".checkpoint\n")
after = PATH.read_bytes()
print("\nthe checkpoint writes the database, and the log is still there:")
file = bytearray(before.ljust(len(after), b"\0"))
for at in range(0, len(after), PAGE_SIZE):
    file[at : at + PAGE_SIZE] = after[at : at + PAGE_SIZE]
    print(f"  stopped after page {at // PAGE_SIZE + 1}: {ask_sqlite(file, log)}")
print(f"the checkpoint is complete: {ask_sqlite(after, b'')}")
remove_files()
