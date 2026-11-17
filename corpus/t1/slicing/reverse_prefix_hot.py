# tier: 1
# features: slicing, lists, jit
# expect: stdout
# In-place reversal of a slice by assigning its reversed copy, in loops hot enough to trace:
# negative, omitted and out-of-range bounds, empty and one-item ranges, mixed item kinds
# (bools stay bools, int subclasses and floats keep their type and value).


class Big(int):
    pass


def flips(perm):
    work = perm[:]
    count = 0
    while work[0]:
        k = work[0] + 1
        work[:k] = work[:k][::-1]
        count += 1
    return count, work


def rotate(items, bounds):
    out = []
    for lo, hi in bounds:
        work = list(items)
        for _ in range(300):
            work[lo:hi] = work[lo:hi][::-1]
        work[lo:hi] = work[lo:hi][::-1]
        out.append(work)
    return out


total = 0
for start in range(400):
    perm = [(start * 7 + i * 3) % 9 for i in range(9)]
    seen = set()
    perm = [p for p in perm if not (p in seen or seen.add(p))]
    perm += [i for i in range(9) if i not in seen]
    count, work = flips(perm)
    total += count * (start + 1)
print(total, work)

items = [0, 1.5, True, Big(7), None, "s", -2.0, False, 3]
bounds = [(0, 9), (2, 5), (-3, None), (None, -4), (4, 4), (5, 6), (7, 100), (-100, 2), (6, 3)]
for row in rotate(items, bounds):
    print([(type(v).__name__, v) for v in row])

floats = [i / 4 for i in range(10)]
for _ in range(1000):
    floats[:7] = floats[:7][::-1]
print(floats)
