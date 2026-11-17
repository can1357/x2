# tier: 3
# features: raise
# expect: stdout
import sys
BIG = 2 ** 61


def misses(n):
    table = {0: 1, 3: 4}
    total = 0
    for i in range(n):
        try:
            total += table[i % 5]
        except KeyError:
            total += BIG if i % 997 == 0 else 1
        except IndexError:
            total -= 1
    return total, sys.exception()


def stops(n):
    total = 0
    for i in range(n):
        it = iter((i, i + 1))
        while True:
            try:
                total += next(it)
            except StopIteration:
                break
    return total


def subclass(n):
    total = 0
    table = {}
    for i in range(n):
        try:
            total += table[i]
        except LookupError:
            total += 2
        if i == n // 2:
            table[i + 1] = 10
    return total


def chained(n):
    seen = 0
    for i in range(n):
        try:
            try:
                {}[i]
            except KeyError:
                raise ValueError(i)
        except ValueError as error:
            seen += isinstance(error.__context__, KeyError)
    return seen


for n in (3, 3000):
    print(misses(n), stops(n), subclass(n), chained(n))
