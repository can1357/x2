# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
# STDOUT: lev 4536
# STDOUT: selects -88802 238 161 4
# STDOUT: mixed 5653.5
# STDOUT: truth 2200 even odd
# STDOUT: chars 29 89
# STDOUT: recur -6557 -47335
# STDOUT: moves -50 50 65788
# STDOUT: enum 4536 612
# STDOUT: py diamonds ok

# `x = a if test else b` and `if test: x = a` with constant or register arms become a SELECT
# on the test's compare once the observed path reaches the join; string units load from
# inline and out-of-line storage alike, also under enumerate and zip; a min/max recurrence
# combines the element stored the iteration before last.


def lev(a, b):
    if len(b) < len(a):
        a, b = b, a
    m, n = len(a), len(b)
    prev = list(range(m + 1))
    curr = [0] * (m + 1)
    for i in range(1, n + 1):
        curr[0] = i
        for j in range(1, m + 1):
            cost = 0 if a[j - 1] == b[i - 1] else 1
            curr[j] = min(prev[j] + 1, curr[j - 1] + 1, prev[j - 1] + cost)
        for j in range(m + 1):
            prev[j] = curr[j]
    return prev[m]


# Short literals keep their units inline; `strip()` and slices of 64 units or more share the
# buffer they came from; `€` makes a two-byte str, whose units the trace does not load.
padded = "  " + "kitten" * 15 + "sitting" * 3 + "  "
words = ["kitten", "sitting", "", "a", "flaw", "lawn", padded.strip(), ("sitting" * 12)[3:],
         "kitten" * 11, "k€tten", "kïtten"]
print("lev", sum(lev(x, y) for x in words for y in words))


def selects(xs):
    s = 0
    names = []
    for i in range(len(xs) - 1):
        a, b = xs[i], xs[i + 1]
        s += 3 if a < b else -5
        s += 7 if a >= b else 11
        s += 1 if a == b else 0
        s += 2 if a != b else 13
        s += 100 if a > b else 200
        s += 17 if a <= b else -1000
        names.append("up" if a <= b else "down")
    return s, names.count("up"), names.count("down"), sum(1 for x in xs if x == xs[0])


xs = [((k * 7919) % 101) - 50 for k in range(400)]
print("selects", *selects(xs))


def mixed(xs):
    # Arms of different types (int and float) keep the guard.
    total = 0.0
    for i in range(len(xs) - 1):
        total += 1 if xs[i] < xs[i + 1] else 2.5
        total += xs[i] if xs[i] > 0 else 0
    return total


print("mixed", mixed(xs))


def truth(n):
    s = 0
    last = ""
    first = ""
    for k in range(n):
        last = "odd" if k % 2 else "even"
        s += 9 if k % 3 else 4
        if k == 0:
            first = last
    return s, first, last


print("truth", *truth(300))


def chars(texts):
    vowels = 0
    hits = 0
    for t in texts:
        for c in t:
            vowels += 1 if c == "e" else 0
        for i in range(len(t)):
            hits += 1 if t[i] == "t" else 0
    return vowels, hits


print("chars", *chars(words))


def recur(vals):
    lo = [0] * len(vals)
    hi = [0] * len(vals)
    lo[0] = hi[0] = vals[0]
    for j in range(1, len(vals)):
        lo[j] = min(vals[j] + 2, lo[j - 1] + 1, vals[j - 1] + 3)
        hi[j] = max(vals[j] - 2, hi[j - 1] + 1, vals[j - 1] - 3)
    return sum(lo) - sum(hi)


# The first crosses the immediate int range (2**46) into big ints.
big = [2**46 - 40 + (k % 7) for k in range(120)]
small = [(k * 37) % 23 - 11 for k in range(300)]
print("recur", recur(big), recur(small))


def moves(xs):
    lo = hi = xs[0]
    s = 0
    for k in range(1, len(xs)):
        x = xs[k]
        if x < lo:
            lo = x
        if x > hi:
            hi = x
        m = x if x < k - 200 else k
        n = lo if x % 3 == 0 else hi
        s += m * 3 + n
    return lo, hi, s


print("moves", *moves(xs))


def lev_enum(a, b):
    if len(b) < len(a):
        a, b = b, a
    row = list(range(len(a) + 1))
    for i, cb in enumerate(b, 1):
        diag = row[0]
        left = i
        row[0] = i
        for j, ca in enumerate(a, 1):
            up = row[j]
            v = diag if ca == cb else diag + 1
            m = (up if up < left else left) + 1
            if m < v:
                v = m
            row[j] = v
            diag = up
            left = v
    return row[-1]


def same(a, b):
    n = 0
    for p, q in zip(a, b):
        n += 1 if p == q else 0
    return n


print("enum", sum(lev_enum(x, y) for x in words for y in words), sum(same(x, y) for x in words for y in words))
print("py diamonds ok")
