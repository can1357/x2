# math.sqrt in hot loops: the domain guard passes NaN (sqrt(nan) is nan) and -0.0 and fails
# below zero (ValueError) on every tier, and the guard folded away on sums of squares
# (nbody's `dx * dx + dy * dy`) still gives the interpreter's results for NaN, infinities,
# signed zeros and underflow.
import math


def show(x):
    if isinstance(x, str):
        return x
    if x == 0.0:
        return "-0.0" if math.copysign(1.0, x) < 0 else "0.0"
    return repr(x)


def norms(xs, ys):
    out = []
    for x, y in zip(xs, ys):
        out.append(math.sqrt(x * x + y * y))
    return out


def roots(xs):
    out = []
    for x in xs:
        try:
            out.append(math.sqrt(x))
        except ValueError as error:
            out.append("ValueError: " + str(error))
    return out


def late(n):
    total = 0.0
    for i in range(n):
        total += math.sqrt(100.0 - i)
    return total


nan = float("nan")
inf = float("inf")
values = [1.5, -2.0, 0.0, -0.0, nan, inf, -inf, 3.0, -1e-300, 1e300] * 30
print(" ".join(show(v) for v in norms(values, values[::-1])[:10]))
print(" ".join(show(v) for v in norms(values, values)[:10]))
results = roots(values)
print(" | ".join(show(v) for v in results[:10]))
print(len(results), sum(isinstance(v, str) for v in results))
try:
    late(300)
except ValueError as error:
    print("late:", error)
print(show(late(101)))
print("sqrt ok")
