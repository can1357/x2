# tier: 7
# features: program, jit, float, pow
# expect: stdout
# `x ** k` with a constant exponent in hot loops, where the trace calls the C library's pow
# on a base it guards positive: bases that leave that case (zero, negative, infinite, NaN)
# and results that overflow must give the interpreter's results and errors.
import math


def powers(values, exponent_case):
    out = []
    for x in values:
        try:
            if exponent_case == 0:
                out.append(x ** 3)
            elif exponent_case == 1:
                out.append(x ** 1.5)
            elif exponent_case == 2:
                out.append(x ** -2)
            else:
                out.append(x ** 0.5)
        except (OverflowError, ZeroDivisionError) as error:
            out.append(type(error).__name__ + ": " + str(error))
    return out


def show(results):
    shown = []
    for r in results:
        if isinstance(r, complex):
            shown.append("complex(%r, %r)" % (r.real, r.imag))
        else:
            shown.append(repr(r))
    return shown


warm = [1.0 + i / 1000 for i in range(3000)]
odd = [0.0, -0.0, -2.0, 2.0, math.inf, -math.inf, math.nan, 1e200, 1e-200, 1.0, 5e-324]
for case in range(4):
    total = 0.0
    for v in powers(warm, case):
        total += v
    print(case, "%.12g" % total)
    print(case, show(powers(warm + odd + warm[:50] + odd, case)[3000:]))
