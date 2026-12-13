# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
# STDOUT: dp 2934
# STDOUT: orders 20
# STDOUT: boundary 72
# STDOUT: floats 320 160 360.0
# STDOUT: py select minmax ok

import math


def lev_single_row(a, b):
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


padded = "  " + "kitten" * 12 + "sitting" * 3 + "  "
words = [
    "kitten", "sitting", "", "a", "flaw", "lawn",
    padded.strip(), ("sitting" * 11)[3:], "k€tten", "kïtten",
]
print("dp", sum(lev_single_row(x, y) for x in words for y in words))


def all_orders(n):
    s = 0
    for i in range(-n, n + 1):
        a = (i * 37) % 97 - 48
        b = (i * 53 - 11) % 97 - 48
        mn1 = a if a < b else b
        mn2 = a if a <= b else b
        mn3 = b if a > b else a
        mn4 = b if a >= b else a
        mx1 = b if a < b else a
        mx2 = b if a <= b else a
        mx3 = a if a > b else b
        mx4 = a if a >= b else b
        c = a
        if b < c:
            c = b
        u = a
        if b > u:
            u = b
        s += mn1 + mn2 + mn3 + mn4 + mx1 + mx2 + mx3 + mx4 + c + u
    return s


print("orders", all_orders(300))


# Exercise ADDVK/SUBVK diamond arms where the source slot is first read in the arm,
# including crossing the 47-bit immediate int boundary (INT_MAX / INT_MIN).
def boundary_diamonds(vals):
    total = 0
    for idx, x in enumerate(vals):
        v = x if idx % 3 == 0 else x + 1
        w = x - 1 if idx % 5 == 0 else x
        total += (v - x) * 3 + (w - x) * 7
    return total


INT_MAX = (1 << 46) - 1
INT_MIN = -(1 << 46)
vals = [0] * 40 + [INT_MAX, INT_MAX - 1, INT_MIN, INT_MIN + 1] * 20
print("boundary", boundary_diamonds(vals))


def float_selects(n):
    xs = [-0.0, 0.0, float("nan"), -1.5, 2.5, 0.0, -0.0]
    ys = [0.0, -0.0, 1.0, float("nan"), 2.5, -0.0, 0.0]
    neg_zeros = 0
    nans = 0
    total = 0.0
    for i in range(n):
        a = xs[i % len(xs)]
        b = ys[i % len(ys)]
        for r in (
            a if a < b else b,
            a if a <= b else b,
            b if a < b else a,
            b if a <= b else a,
        ):
            if math.isnan(r):
                nans += 1
            elif r == 0.0 and math.copysign(1.0, r) < 0:
                neg_zeros += 1
            else:
                total += r
    return neg_zeros, nans, total


print("floats", *float_selects(280))
print("py select minmax ok")
