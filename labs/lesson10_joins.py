"""Lab for lesson 10: what each order of the loops costs, and how the planner finds a good one."""

import itertools
import math

# How many rows each table has.
TABLES = {"people": 50_000, "visits": 100_000, "places": 100}
# The query wants the visits of one person, with the names of the places.
#
#   people.name = 'Ada'   visits.person = people.id   visits.place = places.id
#
# (table, tables that must be outside of it): how many rows the search finds for each outer row
SEARCHES = {
    ("people", frozenset()): 1,  # an index on the name
    ("people", frozenset({"visits"})): 1,  # by id
    ("visits", frozenset({"people"})): 2,  # an index on the person
    ("places", frozenset({"visits"})): 1,  # by id
}


def best_way(table, outer):
    """Return the cost of one run through the loop, and how many rows it finds."""
    rows = TABLES[table]
    ways = [(3 * rows, rows)]  # a scan
    for (name, needs), found in SEARCHES.items():
        if name == table and needs <= outer:
            ways.append((math.log2(rows) + 6 * found, found))
    return min(ways)


def add_loop(plan, table):
    """Put another loop inside of a plan. It runs once for each row that we have until now."""
    cost, rows, order = plan
    loop_cost, found = best_way(table, set(order))
    return cost + rows * loop_cost, rows * found, order + (table,)


def show_all_orders():
    print("the cost of every order:")
    plans = []
    for order in itertools.permutations(TABLES):
        plan = (0, 1, ())
        for table in order:
            plan = add_loop(plan, table)
        plans.append(plan)
    for cost, _, order in sorted(plans):
        print(f"  {' > '.join(order):<26} {cost:>17,.0f}")


def show_search(survivors):
    print(f"\nthe search, with the best {survivors} plans of each round:")
    plans, tried = [(0, 1, ())], 0
    for number in range(1, len(TABLES) + 1):
        longer = [add_loop(plan, t) for plan in plans for t in TABLES if t not in plan[2]]
        tried += len(longer)
        plans = sorted(longer)[:survivors]
        text = ", ".join(f"{' > '.join(order)} ({cost:,.0f})" for cost, _, order in plans)
        print(f"  round {number}: {text}")


def show_growth():
    print("\ntables   all orders   steps with 12 survivors")
    for tables in (3, 5, 10, 20):
        steps, plans = 0, 1
        for left in range(tables, 0, -1):
            steps += plans * left
            plans = min(12, plans * left)
        print(f"{tables:>6} {math.factorial(tables):>12.3g} {steps:>12,}")


show_all_orders()
show_search(2)
show_growth()
