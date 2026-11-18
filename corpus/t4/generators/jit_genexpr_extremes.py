# tier: 4
# features: generators, genexpr, jit
# expect: stdout
# min() and max() over generator expressions in hot loops: int and float items, ties between
# equal items (the first one wins), NaN, empty expressions, lengths that change.


def extremes(n):
    total = 0
    floats = 0.0
    seen = []
    for i in range(n):
        xs = [(i * 7 + k * 3) % 11 for k in range(i % 6 + 1)]
        total += min(x - 5 for x in xs) + max(x * 2 for x in xs)
        fs = [x / 4 for x in xs]
        floats += min(f + 0.5 for f in fs) - max(f - 0.25 for f in fs)
        if i % 211 == 0:
            seen.append((min(x for x in xs), max(-x for x in xs)))
    return total, floats, seen


def ties(n):
    out = []
    zeros = [0.0, -0.0, 0.0]
    nan = float("nan")
    for i in range(n):
        lo = min(z for z in zeros)
        hi = max(z for z in zeros[1:])
        withnan = [nan, 1.0, 2.0] if i % 2 else [1.0, nan, 2.0]
        m = min(v for v in withnan)
        if i % 400 == 0:
            out.append((repr(lo), repr(hi), repr(m)))
    return out


def empties(n):
    errors = 0
    total = 0
    for i in range(n):
        xs = list(range(i % 3))
        try:
            total += max(x for x in xs)
        except ValueError as e:
            errors += 1
            last = str(e)
    return total, errors, last


print(extremes(2000))
print(ties(2000))
print(empties(1500))
