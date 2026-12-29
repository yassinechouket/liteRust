"""Lesson 8. Can two versions of a page have the same checksum?

This lab uses real SQLite. It moves money between two accounts, and calculates the checksum of their
page in the same way as the log does.

Run it with: python labs/lesson08_checksum.py
"""

import os
import sqlite3
import struct
import tempfile

PAGE_SIZE = 4096


def checksum(page):
    first = second = 0
    numbers = struct.unpack(f"<{PAGE_SIZE // 4}I", page)
    for left, right in zip(numbers[::2], numbers[1::2]):
        first = (first + left + second) % 2**32
        second = (second + right + first) % 2**32
    return f"{first:08x} {second:08x}"


def main():
    with tempfile.TemporaryDirectory() as directory:
        path = os.path.join(directory, "bank.db")
        bank = sqlite3.connect(path, isolation_level=None)
        bank.execute(f"PRAGMA page_size = {PAGE_SIZE}")
        bank.execute("CREATE TABLE account(id INTEGER PRIMARY KEY, owner TEXT, balance INT)")
        for number in range(1, 71):
            owner = f"customer number {number:025}"  # so each row has 48 bytes
            bank.execute("INSERT INTO account VALUES (?, ?, 60)", (number, owner))

        def show(amount, to):
            bank.execute("UPDATE account SET balance = 60")
            change = f"UPDATE account SET balance = balance + iif(id = 1, -{amount}, {amount})"
            bank.execute(f"{change} WHERE id IN (1, {to})")
            with open(path, "rb") as file:
                page = file.read()[PAGE_SIZE : 2 * PAGE_SIZE]
            sql = f"SELECT balance FROM account WHERE id IN (1, {to})"
            balances = " and ".join(str(balance) for (balance,) in bank.execute(sql))
            event = f"{amount} from account 1 to {to}"
            print(f"{event:<25}{balances:<12}{checksum(page)}")

        for amount, to in [(0, 2), (32, 2), (31, 2), (16, 2), (16, 3)]:
            show(amount, to)
        bank.close()


if __name__ == "__main__":
    main()
