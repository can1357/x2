# tier: 1
# features: sum, generators, floats, jit
# expect: stdout
# sum() of float generator expressions long enough to trace: compensated totals, signed
# zeros, infinities, NaN, overflow, a float start, and ints or other kinds joining midway.


def show(x):
    return x.hex() if isinstance(x, float) else repr(x)


def cancel(n):
    return sum(i * 0.1 + (1e16 if i % 7 == 3 else 0.0) - (1e16 if i % 7 == 4 else 0.0) for i in range(n))


def special(n, value, at):
    return sum((value if i == at else 0.5) for i in range(n))


big = 1.7e308
print(show(cancel(1000)), show(cancel(3)))
print(show(sum((1e-16 for _ in range(1000)), 1.0)))
print(show(sum((-0.0 for _ in range(500)), -0.0)), show(sum(-0.0 for _ in range(500))))
for value in (float("inf"), float("-inf"), float("nan"), big, -big):
    print(show(special(600, value, 300)))
print(show(sum((big if i % 2 else -big) for i in range(601))))
print(show(sum((big for _ in range(400)), -big)))
print(show(sum((i * 0.25 if i != 450 else 7) for i in range(900))))
print(show(sum((i * 0.25 if i != 450 else 2 ** 80) for i in range(900))))
print(show(sum((i * 0.25 if i != 450 else 1j) for i in range(900))))
print(show(sum((i * 0.25 if i != 450 else True) for i in range(900))))
try:
    sum((i * 0.25 if i != 450 else "x") for i in range(900))
except TypeError as e:
    print(type(e).__name__, e)
