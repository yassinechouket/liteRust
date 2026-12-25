"""Lab for lesson 7: stop a commit without a log after each write, and ask SQLite about the file."""

import sqlite3
import subprocess
import sys
from pathlib import Path

LABS = Path(__file__).parent
PATH = LABS / "crash.db"
STOPPED = LABS / "crash-stopped.db"
PAGE_SIZE = 512
ROWS = 40
CHANGE = "UPDATE fruits SET name = name || ', very ripe' WHERE rowid < 15"
if len(sys.argv) > 1:
    CHANGE = sys.argv[1]


def pages(data):
    return [data[at : at + PAGE_SIZE] for at in range(0, len(data), PAGE_SIZE)]


def ask_sqlite():
    """Returns the number of rows, and a problem that SQLite finds."""
    db = sqlite3.connect(STOPPED)
    try:
        count = f"{len(db.execute('SELECT name FROM fruits').fetchall())} rows"
    except sqlite3.DatabaseError:
        count = "no rows"
    try:
        # The first line of a report only says which tree has the problem.
        problem = db.execute("PRAGMA integrity_check").fetchone()[0].splitlines()[-1]
    except sqlite3.DatabaseError as error:
        problem = error
    db.close()
    return count, problem


def remove_files():
    for path in (PATH, STOPPED):
        for ending in ("", "-wal", "-shm"):
            path.with_name(path.name + ending).unlink(missing_ok=True)


remove_files()
db = sqlite3.connect(PATH)
db.execute(f"PRAGMA page_size = {PAGE_SIZE}")
db.execute("CREATE TABLE fruits(name)")
names = [(f"fruit number {i:02}",) for i in range(ROWS)]
db.executemany("INSERT INTO fruits VALUES (?)", names)
db.commit()
db.close()

before = pages(PATH.read_bytes())
subprocess.run(
    ["cargo", "run", "-q", "--", str(PATH)], input=CHANGE, text=True, check=True, cwd=LABS.parent
)
after = pages(PATH.read_bytes())
print(CHANGE)

# The commit of step 7 extended the file, and then wrote the changed pages in their order.
# Since step 8, a log prevents all of this. The lab for lesson 8 shows the same change.
file = before + [bytes(PAGE_SIZE)] * (len(after) - len(before))
changed = [i for i in range(len(after)) if file[i] != after[i]]
print(f"without a log, the commit writes the pages {[i + 1 for i in changed]}")
for i in [None, *changed]:
    if i is not None:
        file[i] = after[i]
    STOPPED.write_bytes(b"".join(file))
    count, problem = ask_sqlite()
    place = "before the first write" if i is None else f"after page {i + 1}"
    print(f"stopped {place}: {count}, check: {problem}")

remove_files()
