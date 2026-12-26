"""Makes a database with 50,000 people for lesson 9.

Usage: python labs/lesson09_people.py labs/people.db
"""

import pathlib
import sqlite3
import sys

CITIES = 200
PEOPLE = 50_000

path = pathlib.Path(sys.argv[1])
if path.exists():
    sys.exit(f"{path} already exists")
db = sqlite3.connect(path)
db.execute("CREATE TABLE people(id INTEGER PRIMARY KEY, name TEXT, city TEXT, note TEXT)")
rows = (
    # 7919 has no common factor with 50,000, so every number appears once, in a mixed order.
    (i, f"person {i * 7919 % PEOPLE:05}", f"city {i * i % CITIES}", "some longer text " * 4)
    for i in range(1, PEOPLE + 1)
)
db.executemany("INSERT INTO people VALUES (?, ?, ?, ?)", rows)
db.commit()
print(f"{PEOPLE:,} people in {db.execute('PRAGMA page_count').fetchone()[0]:,} pages")
