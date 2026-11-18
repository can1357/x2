# tier: 4
# features: generators, genexpr, jit
# expect: stdout
# Consumers over generator expressions that iterate a fresh enumerate(), zip() or
# reversed(): items whose kind changes in the middle of the expression (a guard there exits
# and the whole expression runs again from the call), lengths that change, and sources that
# differ in length.


def rows(n):
    total = 0
    floats = 0.0
    keep = []
    for i in range(n):
        xs = [(i * 3 + k) % 7 for k in range(i % 5 + 1)]
        if i % 90 == 89:
            xs[len(xs) // 2] = 2.5
        ys = [k - 2 for k in range(i % 4 + 2)]
        total += sum((j + 1) * v for j, v in enumerate(xs)) if i % 90 != 89 else 0
        floats += sum((j + 1) * v for j, v in enumerate(xs)) if i % 90 == 89 else 0.0
        total += sum(a * b for a, b in zip(xs, ys)) if i % 90 != 89 else 0
        total += max(x for x in reversed(xs)) if i % 90 != 89 else 0
        total += min(j - v for j, v in enumerate(ys))
        if all(a <= 6 for a, b in zip(xs, ys)) and any(j == 3 for j, _ in enumerate(ys)):
            total += 1
        if i % 250 == 7:
            keep.append(tuple(j * v for j, v in enumerate(xs)))
            keep.append(sorted(a - b for a, b in zip(xs, ys)))
    return total, floats, keep


def strings(n):
    out = 0
    last = None
    for i in range(n):
        words = ["ab", "c", "def", "gh"][: i % 4 + 1]
        line = ",".join(w for w in reversed(words))
        pairs = dict((w, j) for j, w in enumerate(words))
        out += len(line) + sum(pairs.values())
        if i % 300 == 2:
            last = (line, pairs)
    return out, last


print(rows(2000))
print(strings(1500))
