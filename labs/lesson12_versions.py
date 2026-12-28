"""Lab for lesson 12: several versions of each row, and the rule who sees which one."""


class Store:
    def __init__(self, rows):
        self.now = 0
        # The versions of each row, from the oldest to the newest: (time of the commit, value).
        self.versions = {key: [(0, value)] for key, value in rows.items()}


class Transaction:
    def __init__(self, store):
        self.store = store
        self.start = store.now
        self.changes = {}

    def read(self, key):
        if key in self.changes:
            return self.changes[key]
        for begin, value in reversed(self.store.versions[key]):
            if begin <= self.start:
                return value

    def write(self, key, value):
        self.changes[key] = value

    def commit(self):
        for key in self.changes:
            newest, _ = self.store.versions[key][-1]
            if newest > self.start:
                return f"conflict: {key} has a version from time {newest}"
        self.store.now += 1
        for key, value in self.changes.items():
            self.store.versions[key].append((self.store.now, value))
        return f"ok, time {self.store.now}"


def show(store):
    for key, versions in store.versions.items():
        print(f"  {key:<6}", "  ".join(f"time {begin}: {value}" for begin, value in versions))


print("1. An old transaction keeps its view")
store = Store({"coins": 100})
old = Transaction(store)
for _ in range(3):
    new = Transaction(store)
    new.write("coins", new.read("coins") + 5)
    new.commit()
show(store)
print("  the old transaction sees", old.read("coins"))
print("  a new transaction sees  ", Transaction(store).read("coins"))

print("2. Two transactions add 5 to the same row")
a, b = Transaction(store), Transaction(store)
a.write("coins", a.read("coins") + 5)
b.write("coins", b.read("coins") + 5)
print("  a:", a.commit())
while (result := b.commit()).startswith("conflict"):
    print("  b:", result)
    b = Transaction(store)
    b.write("coins", b.read("coins") + 5)
print("  b:", result)
print("  coins:", Transaction(store).read("coins"))

print("3. Two doctors want to go home, but one of them must stay")
store = Store({"Ada": "works", "Linus": "works"})
a, b = Transaction(store), Transaction(store)
for transaction, me, other in [(a, "Ada", "Linus"), (b, "Linus", "Ada")]:
    if transaction.read(other) == "works":
        transaction.write(me, "is at home")
print("  Ada:  ", a.commit())
print("  Linus:", b.commit())
end = Transaction(store)
print("  Ada", end.read("Ada") + ", Linus", end.read("Linus"))
