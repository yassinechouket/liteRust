"""Create labs/tree.db, a database with trees of different sizes for lesson 2."""

import pathlib
import sqlite3

path = pathlib.Path(__file__).with_name("tree.db")
path.unlink(missing_ok=True)

db = sqlite3.connect(path)
db.execute("CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT, age INTEGER)")
db.execute("CREATE TABLE notes(title TEXT, body TEXT)")
db.executemany(
    "INSERT INTO users(name, age) VALUES (?, ?)",
    ((f"user number {i}", i % 90) for i in range(1, 1_000_001)),
)
db.execute("DELETE FROM users WHERE id BETWEEN 500001 AND 500999")
db.execute("INSERT INTO notes VALUES ('short', 'hi'), ('long', ?)", ("abc " * 5000,))
db.commit()
db.close()

print(f"created {path} with {path.stat().st_size:,} bytes")
