"""Lesson 5: watch a Pratt parser decide which operator gets an operand.

Run: python labs/lesson05_pratt.py "1 - 2 * 3 - 4"
"""

import re
import sys

STRENGTH = {"OR": 1, "AND": 2, "=": 4, "<": 5, ">": 5, "+": 7, "-": 7, "*": 8, "/": 8, "||": 9}


def show(depth, text):
    print("  " * depth + text)


def operators(tokens, weakest, depth):
    """Read an operand, and then all operators that are at least as strong as `weakest`."""
    left = tokens.pop(0)
    show(depth, f"operand {left}")
    while tokens:
        operator = tokens[0]
        strength = STRENGTH[operator]
        if strength < weakest:
            show(depth, f"{operator} has {strength}, but {weakest} is needed: return {left}")
            return left
        show(depth, f"{operator} has {strength}, and {weakest} is needed: take it")
        tokens.pop(0)
        right = operators(tokens, strength + 1, depth + 1)
        left = f"({left} {operator} {right})"
        show(depth, f"now we have {left}")
    show(depth, f"the text ends: return {left}")
    return left


text = " ".join(sys.argv[1:]) or "1 - 2 * 3 - 4"
print(operators(re.findall(r"\w+|\|\||\S", text.upper()), 1, 0))
