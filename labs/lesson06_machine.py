"""Lesson 6: compile a condition to jumps, and watch a small machine run them.

Run: python labs/lesson06_machine.py ["a > 1 AND (b = 2 OR NOT c = 3)"]

The table has the columns a, b, and c. A condition can use =, <, >, AND, OR, NOT,
parentheses, whole numbers, and NULL.
"""

import re
import sys

ROWS = [(1, 2, 3), (5, 2, 3), (5, None, 3), (5, 0, 4)]
OPPOSITE = {"=": "<>", "<": ">=", ">": "<="}


# The parser. Lesson 5 explains it. A tree is a tuple such as (">", "a", 1).
def parse(text):
    tokens = re.findall(r"\d+|\w+|[=<>()]", text)

    def binary(word, inner):
        left = inner()
        while tokens and tokens[0].upper() == word:
            tokens.pop(0)
            left = (word, left, inner())
        return left

    def either():
        return binary("OR", lambda: binary("AND", negation))

    def negation():
        if tokens[0].upper() == "NOT":
            tokens.pop(0)
            return ("NOT", negation())
        if tokens[0] == "(":
            tokens.pop(0)
            inside = either()
            tokens.pop(0)
            return inside
        left, op, right = operand(), tokens.pop(0), operand()
        return (op, left, right)

    def operand():
        token = tokens.pop(0)
        return None if token.upper() == "NULL" else int(token) if token.isdigit() else token

    return either()


class Compiler:
    def __init__(self):
        self.code, self.places = [], {}

    def label(self, name):
        name = name if name not in self.places else f"{name}{len(self.places)}"
        self.places[name] = None
        return name

    def place(self, label):
        self.places[label] = len(self.code)

    def jump_if(self, tree, truth, or_null, target):
        """Jump to the target if the condition is equal to `truth`."""
        op = tree[0]
        if op == "NOT":
            self.jump_if(tree[1], not truth, or_null, target)
        elif op in ("AND", "OR"):
            decides = op == "OR"  # one true is enough for OR, one false for AND
            if truth == decides:
                self.jump_if(tree[1], truth, or_null, target)
                self.jump_if(tree[2], truth, or_null, target)
            else:
                skip = self.label("skip")
                self.jump_if(tree[1], decides, not or_null, skip)
                self.jump_if(tree[2], truth, or_null, target)
                self.place(skip)
        else:
            op = op if truth else OPPOSITE[op]
            self.code.append(["jump", tree[1], op, tree[2], or_null, target])


def show(insn):
    if insn[0] == "jump":
        _, left, op, right, or_null, target = insn
        name = lambda x: "NULL" if x is None else x
        return f"if {name(left)} {op} {name(right)}{' or null' if or_null else ''} goto {target}"
    return " ".join(str(part) for part in insn)


def listing(title, code):
    print(title)
    for address, insn in enumerate(code):
        print(f"  {address}  {show(insn)}")
    print()


def test(op, left, right):
    if left is None or right is None:
        return None
    return {"=": left == right, "<>": left != right, "<": left < right,
            ">": left > right, "<=": left <= right, ">=": left >= right}[op]


def run(code):
    row, at = 0, 0
    while code[at][0] != "halt":
        insn, now = code[at], at
        at += 1
        if insn[0] == "jump":
            _, left, op, right, or_null, target = insn
            value = lambda x: ROWS[row]["abc".index(x)] if isinstance(x, str) else x
            answer = test(op, value(left), value(right))
            if answer or (answer is None and or_null):
                at = target
            result = {None: "NULL", True: "true", False: "false"}[answer]
            print(f"  {now}  {show(insn):<30} {result:<6} -> {at}")
        elif insn[0] == "row":
            print(f"  {now}  result: {ROWS[row]}")
        elif insn[0] == "next":
            row += 1
            if row < len(ROWS):
                at = insn[2]
                print(f"  {now}  next row is {ROWS[row]}")


def main():
    text = sys.argv[1] if len(sys.argv) > 1 else "a > 1 AND (b = 2 OR NOT c = 3)"
    compiler = Compiler()
    top, following = compiler.label("top"), compiler.label("next")
    compiler.place(top)
    compiler.jump_if(parse(text), False, True, following)
    compiler.code.append(["row"])
    compiler.place(following)
    compiler.code += [["next", "goto", top], ["halt"]]

    listing(f"WHERE {text}, with labels:", compiler.code)
    places = ", ".join(f"{name} = {at}" for name, at in compiler.places.items())
    print(f"places: {places}\n")
    for insn in compiler.code:
        if insn[-1] in compiler.places:
            insn[-1] = compiler.places[insn[-1]]
    listing("with addresses:", compiler.code)
    print(f"run, first row is {ROWS[0]}:")
    run(compiler.code)


if __name__ == "__main__":
    main()
