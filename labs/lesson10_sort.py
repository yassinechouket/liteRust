"""Lab for lesson 10: sort more rows than fit into memory, and count the comparisons."""

import random
import struct

MEMORY = 1_000  # rows
ROWS = 10_000

comparisons = 0


class Key:
    """An encoded key that counts how often somebody compares it."""

    def __init__(self, data):
        self.data = data

    def __lt__(self, other):
        global comparisons
        comparisons += 1
        return self.data < other.data


def encode(value, descending=False):
    """Encode a value so that the order of the bytes is the order of SQL."""
    if value is None:
        return b"\x00"
    if isinstance(value, str):
        data = b"\x02" + value.encode() + b"\x00\x00"
    else:
        bits = struct.unpack(">Q", struct.pack(">d", value))[0]
        # A positive number gets a 1 as its first bit. For a negative one, all bits change.
        bits = bits ^ (1 << 63) if bits < 1 << 63 else bits ^ (1 << 64) - 1
        data = b"\x01" + bits.to_bytes(8, "big")
    return bytes(255 - byte for byte in data) if descending else data


def show_keys():
    print("values in the order of their encoded keys:")
    for value in sorted(["ab", 2, None, "b", -1.5, "a", 10, -300], key=encode):
        print(f"  {str(value):>5}  {encode(value).hex(' ')}")
    print("  the same for DESC:", sorted(["ab", 2, "b", -1.5, "a"], key=lambda v: encode(v, True)))


def linear_merge(runs):
    """Compare the first rows of all runs to find the smallest one."""
    runs = [iter(run) for run in runs]
    heads = [next(run) for run in runs]
    while heads:
        best = 0
        for i in range(1, len(heads)):
            if heads[i] < heads[best]:
                best = i
        yield heads[best]
        try:
            heads[best] = next(runs[best])
        except StopIteration:
            del runs[best], heads[best]


def tournament_merge(runs):
    """Play a tournament. After each row, only the games of its winner are played again."""
    size = 1
    while size < len(runs):
        size *= 2
    runs = [iter(run) for run in runs]
    heads = [next(run) for run in runs] + [None] * (size - len(runs))
    winners = [0] * size + list(range(size))

    def play(place):
        left, right = winners[2 * place], winners[2 * place + 1]
        if heads[left] is None or heads[right] is not None and heads[right] < heads[left]:
            left = right
        winners[place] = left

    for place in range(size - 1, 0, -1):
        play(place)
    while heads[winners[1]] is not None:
        run = winners[1]
        yield heads[run]
        heads[run] = next(runs[run], None)
        place = (size + run) // 2
        while place:
            play(place)
            place //= 2


def count(work):
    global comparisons
    comparisons = 0
    result = work()
    return result, comparisons


def show_merge():
    numbers = random.Random(10)
    rows = [Key(encode(numbers.randrange(1_000_000))) for _ in range(ROWS)]
    expected = sorted(row.data for row in rows)

    # Each part fits into memory. In liteRust, the sorted parts go to a temporary file.
    parts = [rows[start : start + MEMORY] for start in range(0, ROWS, MEMORY)]
    runs, sorting = count(lambda: [sorted(part) for part in parts])
    print(f"\n{ROWS:,} rows, and memory for {MEMORY:,}: {len(runs)} sorted runs")
    print(f"  sort the runs:             {sorting:>7,} comparisons")
    for name, merge in (("look at all runs", linear_merge), ("tournament", tournament_merge)):
        merged, merging = count(lambda: list(merge(runs)))
        assert [row.data for row in merged] == expected
        print(f"  merge, {name + ':':<19} {merging:>7,} comparisons")


show_keys()
show_merge()
