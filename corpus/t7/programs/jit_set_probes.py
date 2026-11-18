# tier: 7
# features: jit, set
# expect: stdout

class Override(set):
    def __contains__(self, key):
        return key == 42


def check(table, keys):
    hits = branches = 0
    for key in keys:
        hits += key in table
        if key not in table:
            branches += 1
    return hits, branches


# Specialise the same probe sites on int hits, empty buckets and allocated tables.
items = {1, -1, 9}
print(check(items, [1] * 120 + [True, 1.0, 9.0, 2**70, -1, -2, 10]))
print(check(items, [2] * 120 + [-1, -2, True, 1.0, 2**70]))
items.clear()
print(check(items, [1] * 120))
items.update(range(512))
print(check(items, [0, 42, 511, 512, -1, False, 2**70] * 30))
print(check(frozenset((-1, 1)), [-1, -2, 1.0, 'word', True] * 30))
print(check(Override({1}), [1, 42] * 120))
print(check({True, 9.0, 2**70}, [1, 9, True, 9.0, 2**70, 2**70 + 1] * 30))

# A small table takes perturb steps; a bigger table has room for linear probing.
small = {0, 8, 16}
print(check(small, [8] * 120 + [16, 24, 32, 0]))
small.discard(0)
print(check(small, [8] * 120 + [16, 24, 32, 0]))
linear = set(range(7))
linear.add(38)
print(check(linear, [38] * 120 + [6, 70, 102]))

word = 'a lengthier key not guaranteed to be interned'
print(check({word}, [word] * 120 + [''.join([word[:-1], word[-1]]), 'absent']))


def churn():
    target = {0}
    alias = target
    total = 0
    for i in range(180):
        key = (i % 9) + 1
        target.add(key)
        total += key in alias
        if i % 4 == 0:
            target.remove(key)
        elif i % 4 == 1:
            target.discard(key)
        else:
            target.discard(-key)
        if i == 80:
            alias.update(range(20, 200))
        if i == 140:
            alias.clear()
    return total, len(target), sum(target)


def missing(key):
    table = {key}
    count = 0
    for _ in range(150):
        try:
            table.remove(key)
            count += 1
        except KeyError:
            table.add(key)
    return count, len(table)


print(churn(), missing(1), missing(-1), missing(word))
print(len({i % 31 for i in range(180)}))
