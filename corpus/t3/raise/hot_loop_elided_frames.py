# tier: 3
# features: raise
# expect: stdout
import sys

KIND = ValueError

def d1(i):
    x = i * 2
    raise KIND(x)

def d2(i):
    y = i + 1
    return d1(y)

def d3(i):
    return d2(i - 1)

def d4(i):
    w = i
    return d3(w)

def bare(i):
    if i % 3:
        raise LookupError
    return i

def through(n, f):
    global KIND
    total = 2 ** 46 - n // 2
    for i in range(n):
        if i == n * 3 // 4:
            KIND = KeyError
        try:
            total += f(i)
        except LookupError:
            total += 3
        except ValueError:
            total += 1
    KIND = ValueError
    return total, sys.exception()

def here(n):
    total = 0
    for i in range(n):
        try:
            if i % 3 == 1:
                raise ValueError(i)
            if i % 3 == 2:
                raise KeyError
        except ValueError:
            total += 1
        except LookupError:
            total -= 2
    return total

for n in (4, 3000):
    print(n, here(n), [through(n, f) for f in (d1, d2, d3, d4, bare)])
