# tier: 7
# features: program, jit, float
# expect: stdout
# Half-integer powers in hot loops: `x ** c` for a constant `c` in {±0.5, ±1.5, ..} is
# computed in the trace (the fast path of the runtime's power under a guard that its
# rounding test passes), or by the runtime for larger exponents. Each result must equal,
# bit for bit, the power the runtime computes for an exponent that is not a constant; also
# for bases at the edges of the guarded range, bases that leave it (zero, negative, huge,
# tiny, inf, nan), and among other float values alive at once. (Sums are printed to ten
# digits: a platform's `pow` need not round correctly.)
import math


def lcg(seed):
    while True:
        seed = (seed * 6364136223846793005 + 1442695040888963407) % (1 << 64)
        yield seed


def bases(count, seed, low, high):
    out = []
    for bits in lcg(seed):
        mantissa = 1.0 + (bits >> 12) / float(1 << 52)
        exponent = low + (bits & 0xfff) % (high - low + 1)
        out.append(math.ldexp(mantissa, exponent))
        if len(out) == count:
            return out


def reference(xs, exponents):
    # The exponent is a variable: never the inline path.
    return [[x ** e for x in xs] for e in exponents]


def check(name, got, xs, exponent):
    want = reference(xs, [exponent])[0]
    wrong = sum(1 for a, b in zip(got, want) if a != b)
    print(name, wrong, '%.10e' % math.fsum(got))


def run_m15(xs):
    out = []
    for x in xs:
        out.append(x ** -1.5)
    return out


def run_15(xs):
    out = []
    for x in xs:
        out.append(x ** 1.5)
    return out


def run_05(xs):
    out = []
    for x in xs:
        out.append(x ** 0.5)
    return out


def run_m05(xs):
    out = []
    for x in xs:
        out.append(x ** -0.5)
    return out


def run_25(xs):
    out = []
    for x in xs:
        out.append(x ** 2.5)
        out.append(x ** -2.5)
    return out


def run_35(xs):
    out = []
    for x in xs:
        out.append(x ** 3.5)
        out.append(x ** -3.5)
    return out


def run_big(xs):
    out = []
    for x in xs:
        out.append(x ** 4.5)
        out.append(x ** -8.5)
    return out


def pairs(xs, a, b):
    want = reference(xs, [a, b])
    return [v for pair in zip(want[0], want[1]) for v in pair]


def distances(n):
    # The n-body kernel's shape: two powers among other float values alive at once.
    acc = 0.0
    wrong = 0
    x, y, z = 0.3, -1.7, 2.9
    minus, half = -1.5, 0.5
    for i in range(n):
        dx = x - i * 0.001
        dy = y + i * 0.002
        dz = z - i * 0.0005
        d2 = dx * dx + dy * dy + dz * dz
        mag = 0.01 * (d2 ** -1.5)
        e2 = (dx + 1.0) * (dx + 1.0) + dy * dy
        mag2 = e2 ** 0.5
        if mag != 0.01 * (d2 ** minus) or mag2 != e2 ** half:
            wrong += 1
        acc += dx * mag - dy * mag2 + dz * mag * mag2
    return wrong, acc


def guarded(xs):
    out = []
    for x in xs:
        try:
            out.append(x ** -1.5)
        except ZeroDivisionError:
            out.append('zero')
        except OverflowError:
            out.append('overflow')
    return out


near = bases(4000, 1, -3, 3)
wide = bases(4000, 2, -200, 200)
for name, xs in (('near', near), ('wide', wide)):
    check(name + ' -1.5', run_m15(xs), xs, -1.5)
    check(name + ' 1.5', run_15(xs), xs, 1.5)
    check(name + ' 0.5', run_05(xs), xs, 0.5)
    check(name + ' -0.5', run_m05(xs), xs, -0.5)
mid = bases(4000, 3, -60, 60)
got = run_25(mid)
print('2.5', sum(1 for a, b in zip(got, pairs(mid, 2.5, -2.5)) if a != b), '%.10e' % math.fsum(got))
got = run_35(mid)
print('3.5', sum(1 for a, b in zip(got, pairs(mid, 3.5, -3.5)) if a != b), '%.10e' % math.fsum(got))
small = bases(4000, 5, -20, 20)
got = run_big(small)
print('4.5 -8.5', sum(1 for a, b in zip(got, pairs(small, 4.5, -8.5)) if a != b),
      '%.10e' % math.fsum(got))
wrong, acc = distances(20000)
print('distances', wrong, '%.10e' % acc)
# Perfect squares and powers of two: exact results on every platform.
exact = [float(i * i) for i in range(1, 600)] + [math.ldexp(1.0, e) for e in range(-200, 201, 2)]
print('exact', [v.hex() for v in run_m15(exact)[596:604]], [v.hex() for v in run_15(exact)[:5]],
      run_05(exact)[:8], math.fsum(run_m05(exact)).hex())
# Edges of the guarded range and bases outside it, after the loop is compiled.
edges = near[:300] + [math.ldexp(1.0, 600), math.ldexp(1.0, -600), math.ldexp(1.0, 602),
                      math.ldexp(1.0, -602), 5e-324, 1.7976931348623157e308, float('inf'),
                      0.0, -0.0, 2.2250738585072014e-308] + near[300:600]
out = guarded(edges)
print('edges', [v if isinstance(v, str) else v.hex() for v in out[300:310]],
      '%.10e' % math.fsum(v for v in out if isinstance(v, float)))
mixed = []
for x in near[:200] + [-2.0, -0.25, float('nan')] + near[200:300]:
    mixed.append(x ** 1.5)
print('negative', ['%.9g' % v if isinstance(v, float) else '(%.9g%+.9gj)' % (v.real, v.imag)
                   for v in mixed[199:204]])
