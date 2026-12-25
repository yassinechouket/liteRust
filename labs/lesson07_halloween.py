"""Lab for lesson 7: UPDATE with one pass and with two passes, on a tiny table."""

import sys

STEP = int(sys.argv[1]) if len(sys.argv) > 1 else 2
ROWS = {1: "ada", 2: "linus", 3: "grace"}
LIMIT = 8  # the one-pass version can run forever


def next_rowid(table, after):
    """What a cursor does: find the smallest rowid after the current one."""
    return min((rowid for rowid in table if rowid > after), default=None)


def change(table, rowid):
    """One row of `UPDATE t SET id = id + STEP`."""
    new = rowid + STEP
    note = f", which replaces {table[new]}" if new in table else ""
    name = table.pop(rowid)
    table[new] = name
    print(f"  {name}: {rowid} -> {new}{note}")


def one_pass():
    table = dict(ROWS)
    rowid = next_rowid(table, 0)
    changes = 0
    while rowid is not None:
        if changes == LIMIT:
            print("  ... and so on, without an end")
            return
        change(table, rowid)
        changes += 1
        rowid = next_rowid(table, rowid)
    print(f"  result: {dict(sorted(table.items()))}")


def two_passes():
    table = dict(ROWS)
    rowids = []
    rowid = next_rowid(table, 0)
    while rowid is not None:
        rowids.append(rowid)
        rowid = next_rowid(table, rowid)
    print(f"  list: {rowids}")
    for rowid in rowids:
        change(table, rowid)
    print(f"  result: {dict(sorted(table.items()))}")


print(f"UPDATE OR REPLACE t SET id = id + {STEP}, table: {ROWS}")
print("one pass:")
one_pass()
print("two passes:")
two_passes()
