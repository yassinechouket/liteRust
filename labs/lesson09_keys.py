"""Lab for lesson 9: which rows are neighbours in an index, and what a search costs."""

import math

PEOPLE = [
    (1, "Rome", "Eva"), (2, "Oslo", "Ben"), (3, "Rome", "Ada"), (4, "Bern", "Dan"),
    (5, "Oslo", "Fay"), (6, "Rome", "Cem"), (7, "Bern", "Ada"), (8, "Oslo", "Dan"),
]

# An entry has the columns of the index, and then the rowid.
INDEX = sorted((city, name, rowid) for rowid, city, name in PEOPLE)

CONDITIONS = [
    ("city = 'Oslo'", lambda city, name: city == "Oslo"),
    ("city = 'Oslo' AND name > 'C'", lambda city, name: city == "Oslo" and name > "C"),
    ("city > 'C'", lambda city, name: city > "C"),
    ("name > 'C'", lambda city, name: name > "C"),
]


def show_neighbours():
    print("the index on (city, name):")
    print("  " + "  ".join(f"{city} {name}" for city, name, _ in INDEX))
    for text, test in CONDITIONS:
        marks = ["#" if test(city, name) else "." for city, name, _ in INDEX]
        # All rows are neighbours if there is no gap between the first and the last one.
        is_range = "." not in "".join(marks).strip(".")
        line = "  ".join(f"{mark * 8}" for mark in marks)
        print(f"  {line}  {text}: {'one range' if is_range else 'gaps'}")


# The numbers of liteRust and SQLite. The unit is one comparison during a search.
ROW = 3


def scan(rows):
    return ROW * rows


def search(rows, matches, width):
    # Find the first entry, then read each entry and its row in the table.
    return math.log2(rows) + matches * (ROW * width + ROW)


def show_costs():
    rows, width = 50_000, 2 / 4  # one column and the rowid, in a table with four columns
    print(f"\na table with {rows:,} rows, where a scan costs {scan(rows):,}:")
    for matches in (1, 250, 12_500, 25_000, 40_000):
        cost = search(rows, matches, width)
        choice = "search" if cost < scan(rows) else "scan"
        print(f"  {matches:>6,} matches: a search costs {cost:>9,.0f} -> {choice}")


show_neighbours()
show_costs()
