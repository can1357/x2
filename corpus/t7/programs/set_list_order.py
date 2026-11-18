# tier: 7
# features: jit, set
# expect: stdout

# `list`, `sorted` and `list.extend` of sets and frozensets take the members in iteration
# order, without the set's iterator only for exact sets: a subclass's `__iter__` runs.
class Reversed(set):
    def __iter__(self):
        return iter(sorted(set.__iter__(self), reverse=True))


class Plain(frozenset):
    pass


def same_order(members):
    stepped = []
    for item in members:
        stepped.append(item)
    extended = [0]
    extended.extend(members)
    return list(members) == stepped == extended[1:] and len(stepped) == len(members)


def listed(members):
    return list(members)


def grow_while_iterating(members):
    try:
        for value in members:
            members.add(value + 100)
    except RuntimeError as error:
        return type(error).__name__, str(error)
    return None


total = 0
for round_number in range(400):
    unique = {(value * 7 + round_number) % 73 for value in range(60) if value % 5}
    ordered = sorted(unique)
    total += sum(ordered[1::2]) + len(listed(unique))
print(total)

print(same_order({"a", "b", 3, 4.5, None, (1, 2)}))
grown = set(range(10))
for value in range(10, 100, 9):
    grown.add(value)
    grown.discard(value - 10)
print(same_order(grown), sorted(grown))
print(same_order(frozenset(range(50, 0, -3))), same_order(set()), same_order(frozenset()))
print(listed(Reversed({5, 1, 9})), sorted(Reversed({5, 1, 9})))
print(sorted(Plain({3, 1, 2})), same_order(Plain({3, 1, 2})))
items = [0]
items.extend({7, 8, 9})
items.extend(frozenset())
items.extend(set())
print(sorted(items), len(items))
print(grow_while_iterating(set(range(5))))
