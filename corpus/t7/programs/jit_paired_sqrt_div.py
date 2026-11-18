# tier: 7
# features: program, jit, float, attributes
# expect: stdout
# Square roots and divisions a trace computes two at a time (one packed operation for two
# independent `math.sqrt` calls or float divisions of a loop body, the second moved up to the
# first). Every result must be the bits the interpreter computes one at a time: for random
# values, zeros of both signs, subnormals, huge and tiny values, infinities and NaN; a
# negative root must still raise ValueError and a zero divisor ZeroDivisionError, at the
# iteration and with the state the unpacked loop has; and an n-body step, whose pair loops
# unroll into one trace, must give the same positions.
import math


def lcg(seed):
    while True:
        seed = (seed * 6364136223846793005 + 1442695040888963407) % (1 << 64)
        yield seed


def randoms(count, seed, low, high):
    out = []
    for bits in lcg(seed):
        mantissa = 1.0 + (bits >> 12) / float(1 << 52)
        exponent = low + (bits & 0xfff) % (high - low + 1)
        out.append(math.ldexp(mantissa, exponent))
        if len(out) == count:
            return out


INF = float('inf')
NAN = float('nan')
SPECIAL = [0.0, -0.0, 1.0, 2.25, 3.0, 5e-324, 1e-310, 2.2250738585072014e-308, 1e-160, 1e155,
           1.7976931348623157e308, INF, 0.1, 49.0]
SIGNED = SPECIAL + [-1.0, -2.25, -5e-324, -1e155, -INF, NAN]


def one_root(xs):
    out = []
    for x in xs:
        out.append(math.sqrt(x))
    return out


def two_roots(xs, ys):
    out = []
    for i in range(len(xs)):
        a = xs[i]
        b = ys[i]
        out.append(math.sqrt(a))
        out.append(math.sqrt(b))
    return out


def one_quotient(ns, ds):
    out = []
    for i in range(len(ns)):
        out.append(ns[i] / ds[i])
    return out


def two_quotients(n1, d1, n2, d2):
    out = []
    for i in range(len(n1)):
        a = n1[i]
        b = d1[i]
        c = n2[i]
        d = d2[i]
        q = a / b
        r = c / d
        out.append(q)
        out.append(r)
    return out


def four(xs, ys, scale):
    # Two roots feeding two quotients, and a quotient of the two roots.
    out = []
    for i in range(len(xs)):
        a = xs[i]
        b = ys[i]
        ra = math.sqrt(a)
        rb = math.sqrt(b)
        qa = scale / (ra + 1.0)
        qb = scale / (rb + 2.0)
        out.append(ra * qb - rb * qa)
        out.append(qa / qb)
    return out


def four_single(xs, ys, scale):
    out = []
    for i in range(len(xs)):
        a = xs[i]
        b = ys[i]
        ra = math.sqrt(a)
        out.append(ra)
    roots_b = one_root(ys)
    result = []
    for i in range(len(xs)):
        ra = out[i]
        rb = roots_b[i]
        qa = scale / (ra + 1.0)
        result.append(qa)
    qbs = one_quotient([scale] * len(xs), [rb + 2.0 for rb in roots_b])
    final = []
    for i in range(len(xs)):
        final.append(out[i] * qbs[i] - roots_b[i] * result[i])
        final.append(result[i] / qbs[i])
    return final


def powers(xs, ys):
    out = []
    for i in range(len(xs)):
        a = xs[i]
        b = ys[i]
        out.append(a ** -1.5)
        out.append(b ** -1.5)
    return out


def same(got, want):
    # Bit for bit: the sign of a zero counts, every NaN is a NaN.
    return sum(1 for a, b in zip(got, want) if a.hex() != b.hex()) + abs(len(got) - len(want))


def interleave(xs, ys):
    return [v for pair in zip(xs, ys) for v in pair]


def total(values):
    # A digest of the finite values' bits (mantissas and exponents as integers).
    digest = 0
    for v in values:
        if v == v and abs(v) != INF:
            mantissa, exponent = math.frexp(v)
            digest = (digest * 31 + int(mantissa * 9007199254740992.0) + exponent) % 1000000007
    return digest


class Body:
    def __init__(self, x, y, z, vx, vy, vz, m):
        self.x = x
        self.y = y
        self.z = z
        self.vx = vx
        self.vy = vy
        self.vz = vz
        self.m = m


def advance(bodies, dt, steps):
    n = len(bodies)
    for _ in range(steps):
        for i in range(n):
            b1 = bodies[i]
            for j in range(i + 1, n):
                b2 = bodies[j]
                dx = b1.x - b2.x
                dy = b1.y - b2.y
                dz = b1.z - b2.z
                d2 = dx * dx + dy * dy + dz * dz
                mag = dt / (d2 * math.sqrt(d2))
                b1.vx -= dx * b2.m * mag
                b1.vy -= dy * b2.m * mag
                b1.vz -= dz * b2.m * mag
                b2.vx += dx * b1.m * mag
                b2.vy += dy * b1.m * mag
                b2.vz += dz * b1.m * mag
        for b in bodies:
            b.x += dt * b.vx
            b.y += dt * b.vy
            b.z += dt * b.vz


# Random values of every magnitude, then every pair of special values (several times over,
# so that the compiled loop meets them).
xs = randoms(3000, 1, -1000, 1000) + [a for a in SPECIAL for _ in SPECIAL] * 6
ys = randoms(3000, 2, -1070, 1020) + [b for _ in SPECIAL for b in SPECIAL] * 6
got = two_roots(xs, ys)
print('roots', len(got), same(got, interleave(one_root(xs), one_root(ys))), total(got))
print('roots special', [v.hex() for v in two_roots(SPECIAL, SPECIAL[::-1])[:12]])

n1 = randoms(3000, 3, -600, 600) + [a for a in SIGNED for _ in SIGNED] * 4
d1 = randoms(3000, 4, -600, 600) + [b for _ in SIGNED for b in SIGNED if True] * 4
d1 = [d if d != 0.0 else 3.0 for d in d1]
n2 = d1[::-1]
d2 = [n if n != 0.0 else -7.0 for n in n1[::-1]]
got = two_quotients(n1, d1, n2, d2)
print('quotients', len(got), same(got, interleave(one_quotient(n1, d1), one_quotient(n2, d2))),
      total(got))
print('quotients special', [v.hex() for v in two_quotients(SIGNED[:10], [3.0] * 10,
                                                           [1.0] * 10, SIGNED[10:])[:16]])

ps = randoms(4000, 5, -40, 40)
qs = randoms(4000, 6, -300, 300)
got = four(ps, qs, 0.75)
print('four', len(got), same(got, four_single(ps, qs, 0.75)), total(got))

minus = -1.5
got = powers(ps, qs)
print('powers', len(got), same(got, interleave([p ** minus for p in ps], [q ** minus for q in qs])))

# A negative root and a zero divisor deep in a compiled loop: the exception of the
# interpreter, at its iteration.
bad = randoms(2000, 7, -10, 10)
for where, value in ((1500, -4.0), (1501, -0.5), (1999, -INF)):
    left = list(bad)
    right = list(bad)
    (left if where % 2 == 0 else right)[where] = value
    try:
        print('unexpected', len(two_roots(left, right)))
    except ValueError as error:
        print('negative root at', where, value, type(error).__name__)
    # A NaN is no error.
    right[where] = NAN
    left[where] = 4.0
    print('nan root', [v.hex() for v in two_roots(left, right)[2 * where:2 * where + 2]])
for where, first in ((1200, True), (1201, False), (1999, False)):
    da = list(bad)
    db = list(bad)
    (da if first else db)[where] = 0.0
    try:
        print('unexpected', len(two_quotients(bad, da, bad, db)))
    except ZeroDivisionError as error:
        print('zero divisor at', where, first, error)
    (da if first else db)[where] = -0.0
    try:
        print('unexpected', len(two_quotients(bad, da, bad, db)))
    except ZeroDivisionError as error:
        print('negative zero divisor at', where, first, error)

system = [Body(0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 39.47841760435743),
          Body(4.84143144246472090, -1.16032004402742839, -0.103622044471123109,
               0.606326392995832, 2.81198684491626, -0.02521836165988763, 0.03769367487038949),
          Body(8.34336671824457987, 4.12479856412430479, -0.403523417114321381,
               -1.0107743461787924, 1.8256623712304119, 0.008415761376584154,
               0.011286326131968767),
          Body(12.8943695621391310, -15.1111514016986312, -0.223307578892655734,
               1.0827910064415354, 0.8687130181696082, -0.010832637401363636,
               0.0017237240570597112),
          Body(15.3796971148509165, -25.9193146099879641, 0.179258772950371181,
               0.979090732243898, 0.5946989986476762, -0.034755955504078104,
               0.0020336868699246304)]
advance(system, 0.01, 3000)
print('bodies', [b.x.hex() for b in system], [b.vz.hex() for b in system])
