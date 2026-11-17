# tier: 1
# features: builtins, lists, jit
# expect: stdout
# max()/min() of short lists and tuples built in a hot loop (`[x] + [...]` concatenation):
# ints, floats, ties, NaN, lengths that change, items of mixed kinds; sum() of int lists,
# long lists and sums past 64 bits.
import math


def run(n):
    ints = floats = 0
    for i in range(n):
        values = [i % 5] + [i % 7, i % 3]
        ints += max(values) - min(values) + max((i % 4, 2))
        floats += max([0.5 * (i % 3), 1.0]) + min((2.5, i % 2 * 1.0, 1.5))
    print("plain", ints, floats)


def shapes(n):
    out = []
    for i in range(n):
        values = [i % 9] + [k for k in range(i % 4)]
        out.append(max(values) * 10 + min(values))
    print("shapes", sum(out), out[:12])


def odd(n):
    acc = []
    for i in range(n):
        if i % 100 == 99:
            items = [1, 2.5, True]
        elif i % 3 == 0:
            items = [math.nan, 1.0] if i % 2 else [1.0, math.nan]
        else:
            items = [3.0, 1.0, 3.0]
        acc.append(repr(max(items)) + repr(min(items)))
    print("odd", acc[-3:], len(set(acc)))


def long(n):
    acc = 0
    for i in range(n):
        values = [k * (i % 7) - 30 for k in range(9 + i % 20)]
        acc += max(values) - min(values) + sum(values) + sum(values[i % 3:i % 3])
        if i % 500 == 499:
            acc += int(sum([10**18, 10**18, i]) % 1000) + sum([True, 2])
            acc += int(max([0.5, math.nan] + [1.5] * 9) * 2) + len(repr(min([math.nan] * 10)))
    print("long", acc)


run(5000)
shapes(5000)
long(5000)
odd(5000)
print(max([math.nan, 1.0]), max([1.0, math.nan]), min([2, 2.0]), max([2.0, 2]))
