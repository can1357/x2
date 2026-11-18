# tier: 4
# features: jit, set
# expect: stdout
# Sets whose keys are removed and added back in a hot loop (nqueens' pattern): the re-add
# lands in the deleted entry's bucket; membership and sizes as CPython's with colliding
# keys, key 0 and -1, a key present further along its probe, and a growing set.


def run(n):
    cols, diag = set(), set()
    trail = []
    for i in range(n):
        c = i % 11
        d = (i * 7) % 23 - 11
        if c not in cols and d not in diag:
            cols.add(c)
            diag.add(d)
        if i % 3 == 0:
            cols.discard((i // 3) % 11)
            diag.discard(d)
        if i % 5 == 0:
            cols.add(c + 32)
            cols.add(c + 64)
            cols.remove(c + 32)
            cols.add(c + 32)
            cols.discard(c + 64)
        if i % 7 == 0:
            for k in (0, -1, -2, 8, 16):
                diag.add(k)
                diag.discard(k)
                diag.add(k)
        if i % 1000 == 999:
            trail.append((len(cols), len(diag), sorted(cols)[:6], sorted(diag)[:6]))
    grow = set()
    for i in range(3000):
        grow.add(i % 97)
        if i % 4:
            grow.discard((i * 13) % 97)
    return trail, sorted(cols), sorted(diag), len(grow), sorted(grow)[:10]


for row in run(6000):
    print(row)
