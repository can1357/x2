# tier: 7
# features: program, closures, decorators, recursion, dict
# expect: stdout
def memo(function):
    cache = {}
    def wrapped(*args):
        if args not in cache:
            cache[args] = function(*args)
        return cache[args]
    wrapped.cache = cache
    return wrapped

@memo
def lcs(a, b):
    if not a or not b:
        return ''
    if a[-1] == b[-1]:
        return lcs(a[:-1], b[:-1]) + a[-1]
    left, right = lcs(a[:-1], b), lcs(a, b[:-1])
    return left if len(left) >= len(right) else right

@memo
def edit(a, b):
    if not a or not b:
        return max(len(a), len(b))
    return min(edit(a[:-1], b) + 1, edit(a, b[:-1]) + 1,
               edit(a[:-1], b[:-1]) + (a[-1] != b[-1]))

@memo
def knapsack(items, capacity):
    if not items:
        return 0, ()
    weight, value = items[-1]
    best = knapsack(items[:-1], capacity)
    if weight <= capacity:
        score, chosen = knapsack(items[:-1], capacity - weight)
        take = score + value, chosen + (len(items) - 1,)
        if take[0] > best[0]:
            best = take
    return best

for a, b in [('', 'a'), ('abc', 'abc'), ('ABCBDAB', 'BDCABA'), ('é😀a', '😀éa')]:
    result = lcs(a, b)
    print('lcs', repr(a), repr(b), repr(result), len(result))
for a, b in [('', ''), ('', 'abc'), ('kitten', 'sitting'), ('é😀', '😀é')]:
    print('edit', repr(a), repr(b), edit(a, b), edit(b, a))
items = ((2, 3), (3, 4), (4, 5), (0, 2), (1, -5))
for capacity in (0, 3, 5, 9):
    print('knapsack', capacity, knapsack(items, capacity))
before = len(knapsack.cache)
print('repeat', knapsack(items, 5), len(knapsack.cache) == before)
print('cache sizes', len(lcs.cache), len(edit.cache), len(knapsack.cache))
