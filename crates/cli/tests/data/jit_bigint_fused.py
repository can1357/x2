# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
# STDOUT: 0 True (0, 0, 0) (0, 0, 0)
# STDOUT: 1 True (0, 0, 0) (1, 1, 1)
# STDOUT: 63 True (1, 1, 1) (63, 291169440, 1099511627775)
# STDOUT: 64 True (6, 49, 49) (64, 491692021, 1098907647999)
# STDOUT: 65 True (6, 42, 42) (64, 965081103, 1099511617367)
# STDOUT: 127 True (127, 391495577, 1099511627775) (127, 570878948, 962072673053)
# STDOUT: 128 True (128, 199567273, 1099511627775) (128, 379407644, 1098706321407)
# STDOUT: 129 True (129, 666748198, 1099511627775) (129, 723049340, 1099410866175)
# STDOUT: 191 True (191, 960967302, 1099511627775) (191, 788772512, 1099486445566)
# STDOUT: 192 True (192, 317809823, 1099511627775) (192, 178764041, 1099385798655)
# STDOUT: 300 True (300, 291461876, 1099511627775) (300, 570156476, 1086593171259)
# STDOUT: 1000 True (1000, 191782172, 1099511627775) (1000, 845179658, 584114765823)
# STDOUT: 4096 True (4096, 606277621, 1099511627775) (4096, 476132310, 1099511627775)
# STDOUT: 16384 True (16384, 614361448, 1099511627775) (16382, 545424828, 1099511627775)
# STDOUT: 20000 True (20000, 534363876, 1099511627775) (20000, 249837802, 1099511627775)
# STDOUT: ((709, 601462833, 820706992771), (2, 1000000005, -2), False, True)
# STDOUT: ((710, 202925642, 820706992771), (501, 609516997, -549755813888), False, True)
# STDOUT: ((711, 281987223, 820706992771), (2, 1000000005, -2), False, True)
# STDOUT: [-38, -1211, -37380, -1125501, -33833794, -1015030851, -31189123172, -962551057533, -29701366874946, -919638532711491]
# STDOUT: [('int', (304, 398012970, 618475290624)), ('int', (304, 398012970, 618475290624)), ('int', (304, 398012970, 618475290624)), ('int', (304, 398012970, 618475290624)), ('int', (304, 398012970, 618475290624)), ('int', (304, 398012970, 618475290624)), ('int', (201, 499445080, 549755813888)), ('int', (200, 499445071, 1099511627775)), ('int', (304, 398012970, 618475290624)), ('int', (201, 499445116, 549755813888)), "unsupported operand type(s) for +: 'int' and 'str'", ('int', (304, 398012970, 618475290624))]
# STDOUT: [('int', (302, 966181072, 824633720832)), ('int', (301, 322063106, 549755813888))]
# STDOUT: [(301, 644101507, 1099511627775), (301, 644101507, 1099511627775), (301, 644101507, 1099511627775), (301, 644101507, 1099511627775), (301, 644101507, 1099511627775), (301, 644101507, 1099511627775), "unsupported operand type(s) for |: 'float' and 'int'", (301, 644101507, 1099511627775), "unsupported operand type(s) for |: 'float' and 'int'"]
# STDOUT: [(301, 298422045, 549755813888), (301, 298422045, 549755813888), (301, 298422045, 549755813888), (301, 298422045, 549755813888), (301, 298422045, 549755813888), (301, 298422045, 549755813888), "unsupported operand type(s) for &: 'float' and 'int'"]
# STDOUT: (900, 628089108, 1065149808637) True True
# STDOUT: (499, 246066255, 640521643018)
# STDOUT: (2999, 843396600, 1069044026139) (2897, 772166655, 700473560296) (1, 1, 1)
# STDOUT: (1338, 934078787, 587332522993) (1338, 844812477, 597669030050) True
# STDOUT: [('int', (3, 5, 5), (301, 821495835, 549755813888), (304, 571966643, 549755813888)), ('int', (3, 5, 5), (301, 821495835, 549755813888), (304, 571966643, 549755813888)), ('int', (1, 1, 1), (201, 499445072, 549755813888), (204, 995560556, 549755813888)), ('int', (3, 5, 5), (301, 821495835, 549755813888), (304, 571966643, 549755813888)), ('int', (200, 499445067, 1099511627775), (300, 177394307, -1099511627775), (303, 919709475, -1099511627775)), ('int', (3, 5, 5), (301, 821495835, 549755813888), (304, 571966643, 549755813888)), ('int', (3, 7, 7), (201, 499445078, 549755813888), (204, 995560610, 549755813888))]
# STDOUT: True 30
# STDOUT: (2000, 279456470, 1099511627775) (1999, 411302920, 632308155116) (2000, 423937302, 1099511627775) (1998, 200313302, 619040627305)
# STDOUT: True
# STDOUT: ((401, 199033073, 549755813888), (401, 199098509, 549755813888), (23, 8388480, 8388480)) ((401, 199033073, 549755813888), None, (23, 8388480, 8388480)) ((401, 199033073, 549755813888), (401, 199098509, 549755813888), (23, 8388480, 8388480))
# STDOUT: [((401, 198967592, 549755813888), None, "unsupported operand type(s) for +: 'int' and 'str'")]
# STDOUT: 60 60 30763287
# STDOUT: 60 60 30763287
# STDOUT: 60 60 30763287
# STDOUT: 60 60
# STDOUT: (20603, 138453491, 577241531437) True
# STDOUT: (129, 279052102, 674449866452) (3005, 392517074, 824633720831) True True int
# STDOUT: True (3000, 697614733, 1099511627775)
# Fused big-int regions (jit-ir.md §2.1): chains of exact-int &, |, ^, +, - and << walked
# limb by limb in one call, outputs reusing dead storage. Every case checks values against
# a recomputation and that nothing a program holds changes.


def digest(x):
    top = abs(x) >> max(0, x.bit_length() - 40)
    return (x.bit_length(), x % 1000000007, top if x >= 0 else -top)


def myers(tbl, valid, row0, codes, keep=None):
    pv = valid
    mv = 0
    for c in codes:
        eq = tbl[c]
        xv = eq | mv
        xh = (((eq & pv) + pv) ^ pv) | eq
        ph = ((mv | ((xh | pv) ^ valid)) << 1) | row0
        mh = (pv & xh) << 1
        pv = (mh | ((xv | ph) ^ valid)) & valid
        mv = ph & xv
        if keep is not None:
            keep.append((xv, xh, ph, mh, pv, mv))
    return pv, mv


def reference(tbl, valid, row0, codes):
    # The same recurrence over Python's own operators, one value at a time.
    out = []
    pv, mv = valid, 0
    for c in codes:
        eq = tbl[c]
        t = eq & pv
        t = t + pv
        t = t ^ pv
        xh = t | eq
        xv = eq | mv
        t = xh | pv
        t = t ^ valid
        t = mv | t
        t = t << 1
        ph = t | row0
        mh = (pv & xh) << 1
        t = xv | ph
        t = t ^ valid
        t = mh | t
        pv = t & valid
        mv = ph & xv
        out.append((xv, xh, ph, mh, pv, mv))
    return out


def lcg(seed):
    while True:
        seed = (seed * 6364136223846793005 + 1442695040888963407) & (2**64 - 1)
        yield seed


def bits(gen, n):
    x = 0
    for _ in range((n + 63) // 64):
        x = (x << 64) | next(gen)
    return x >> ((-n) % 64)


def widths():
    gen = lcg(7)
    for n in [0, 1, 63, 64, 65, 127, 128, 129, 191, 192, 300, 1000, 4096, 16384, 20000]:
        valid = (1 << n) - 1
        tbl = [bits(gen, n) & valid for _ in range(4)]
        row0 = bits(gen, n) & valid
        codes = bytes(next(gen) % 4 for _ in range(40))
        keep = []
        pv, mv = myers(tbl, valid, row0, codes, keep)
        ok = keep == reference(tbl, valid, row0, codes)
        print(n, ok, digest(pv), digest(mv))


def negatives():
    # Two's complement through the limbs: negative operands, ~x, differences below zero.
    gen = lcg(11)
    a = bits(gen, 700) - (1 << 699)
    b = -bits(gen, 260)
    out = []
    for i in range(12):
        c = (a & ~b) - (b << 3) + (a ^ -1)
        d = (c | b) - a - (1 << 500)
        e = (d ^ (a - b)) & ~c
        a, b = e - d, c ^ e
        out.append((digest(a), digest(b), a < 0, b < 0))
    for row in out[-3:]:
        print(row)
    small = []
    x = -1
    for i in range(10):
        y = (x << 5) - x - (x & 7)
        x = (y ^ ~x) | (y & -100)
        small.append(x)
    print(small)


def bools_and_subclasses():
    class Big(int):
        pass

    class Odd(int):
        def __or__(self, other):
            return "or"

        def __add__(self, other):
            return "add"

    big = (1 << 300) + 12345
    mask = (1 << 200) - 1
    out = []
    for x in [big] * 6 + [True, False, Big(big), Big(5), Odd(big), big]:
        try:
            r = ((x & mask) + (x | mask)) ^ (x << 3)
            out.append(r if isinstance(r, str) else (type(r).__name__, digest(r)))
        except TypeError as e:
            out.append(str(e))
    print(out)
    y = big
    res = []
    for x in [big] * 6 + [True]:
        r = ((y ^ x) + (x & y)) | (x << 1)
        res.append((type(r).__name__, digest(r)))
    print(res[-2:])


def floats():
    big = (1 << 300) + 1
    mask = (1 << 100) + 7
    out = []
    for x in [big] * 6 + [1.5, big, 2.5]:
        try:
            r = ((x + mask) | mask) ^ (x - mask)
            out.append(digest(r))
        except TypeError as e:
            out.append(str(e))
    print(out)
    out = []
    for x in [big] * 6 + [0.5]:
        try:
            r = (mask | big) + (x & mask)
            out.append(digest(r))
        except TypeError as e:
            out.append(str(e))
    print(out)


def aliasing():
    gen = lcg(3)
    x = bits(gen, 900)
    y = x
    snap = int(str(x))
    acc = []
    for i in range(10):
        z = (x | x) + (x & y) + (y ^ x)
        w = (z << 2) | (z + z)
        acc.append(digest(w))
    print(acc[-1], x == snap, y is x)
    v = bits(gen, 500)
    for i in range(10):
        v = (v + v) ^ (v | (v << 1))
    print(digest(v))
    # The previous `o` is read after the new one is computed, by another name.
    o = bits(gen, 3000)
    k = bits(gen, 2900)
    y = bits(gen, 2800)
    m = (1 << 3000) - 1
    acc = 0
    for i in bytes(range(12)):
        old = o
        o = ((k | i) + y) & m
        z = old ^ o
        old = z
        acc = acc ^ z
    print(digest(acc), digest(o), digest(z))


def identities():
    # A small region's operations may hand back an operand itself (`x & x` is `x`); the next
    # iteration, wide enough for the limb loop, must not reuse that operand's storage.
    gen = lcg(13)
    base = bits(gen, 1270)
    xs = [base] + [bits(gen, 1290 + 7 * i) for i in range(8)]
    snap = [int(hex(x), 16) for x in xs]
    k = bits(gen, 1000)
    acc = 0
    for x in xs:
        w = x & x
        v = (w | k) + 1
        acc = acc ^ v
    print(digest(acc), digest(w), [int(hex(x), 16) for x in xs] == snap)


def replayed():
    # A region whose call declines (an int subclass, a bool, a negative value) resumes the
    # interpreter at its first operation.
    class Big(int):
        pass

    big = (1 << 300) + 5
    m = (1 << 200) - 1
    out = []
    for x in [big] * 8 + [Big(big), True, big, -big, big, Big(7)]:
        a = x & m
        b = a + (x | m)
        c = (b << 3) ^ a
        out.append((type(c).__name__, digest(a), digest(b), digest(c)))
    print(out[7:])


def kept_outside():
    # Values a program keeps (a list, an older name, a later iteration's operand) never change.
    gen = lcg(5)
    n = 2000
    valid = (1 << n) - 1
    tbl = [bits(gen, n) for _ in range(3)]
    row0 = bits(gen, n)
    history = []
    pv, mv = valid, 0
    older = None
    for i in range(30):
        eq = tbl[i % 3]
        old_pv = pv
        xh = (((eq & pv) + pv) ^ pv) | eq
        ph = ((mv | ((xh | pv) ^ valid)) << 1) | row0
        pv = (((pv & xh) << 1) | ((eq | ph) ^ valid)) & valid
        mv = ph & eq
        history.append((int(str(old_pv)), old_pv, xh, ph))
        if i == 15:
            older = (pv, mv)
    print(all(a == b for a, b, _, _ in history), len({id(h[2]) for h in history}))
    print(digest(older[0]), digest(older[1]), digest(pv), digest(mv))
    snap = [int(str(h[2])) for h in history]
    print(snap == [h[2] for h in history])


def mid_chain():
    # An exit inside a region (a type change, an exception) replays it from its start:
    # the locals bound before the failing operation hold their values.
    big = (1 << 400) + 99
    items = [big] * 8 + [big + 1.0, big] + [big] * 3
    out = []
    for item in items:
        a = big | 0xFFFF
        try:
            b = (a ^ item) + a
        except TypeError:
            b = None
        c = (a << 7) & ((1 << 405) - 1)
        out.append((digest(a), None if b is None else digest(b), digest(c)))
    print(out[7], out[8], out[9])
    seq = [big] * 6 + ["x", big]
    log = []
    for s in seq:
        u = v = None
        try:
            u = big ^ 0x55
            v = u + s
            w = v | big
        except TypeError as e:
            log.append((digest(u), v, str(e)))
    print(log)


MYERS_VALID = (1 << 4000) - 1
MYERS_TBL = [(0x9E3779B97F4A7C15 * (k + 1)) ** 70 & MYERS_VALID for k in range(4)]


def kept_in_dict(codes, d):
    valid, tbl = MYERS_VALID, MYERS_TBL
    pv, mv = valid, 0
    for c in codes:
        d[len(d)] = pv
        eq = tbl[c]
        xv = eq | mv
        xh = (((eq & pv) + pv) ^ pv) | eq
        ph = (mv | ((xh | pv) ^ valid)) << 1
        mh = (pv & xh) << 1
        pv = (mh | ((xv | ph) ^ valid)) & valid
        mv = ph & xv
    return list(d.values())


def kept_in_set(codes, s):
    valid, tbl = MYERS_VALID, MYERS_TBL
    pv, mv = valid, 0
    for c in codes:
        s.add(pv)
        eq = tbl[c]
        xv = eq | mv
        xh = (((eq & pv) + pv) ^ pv) | eq
        ph = (mv | ((xh | pv) ^ valid)) << 1
        mh = (pv & xh) << 1
        pv = (mh | ((xv | ph) ^ valid)) & valid
        mv = ph & xv
    return list(s)


def kept_in_list(codes, lst):
    valid, tbl = MYERS_VALID, MYERS_TBL
    pv, mv = valid, 0
    for c in codes:
        lst.insert(0, pv)
        eq = tbl[c]
        xv = eq | mv
        xh = (((eq & pv) + pv) ^ pv) | eq
        ph = (mv | ((xh | pv) ^ valid)) << 1
        mh = (pv & xh) << 1
        pv = (mh | ((xv | ph) ^ valid)) & valid
        mv = ph & xv
    return lst


def kept_by_helpers():
    # The carried value stored through a helper call (a dict, set or list insert) before
    # the next iteration: the body copy must not reuse that value's storage.
    codes = bytes(k % 4 for k in range(60))
    s = set()
    for vals in (kept_in_dict(codes, {}), kept_in_set(codes, s), kept_in_list(codes, [])):
        print(len(vals), len({id(v) for v in vals}), sum(v % 1000003 for v in vals))
    print(sum(1 for v in s if v in s), sum(1 for v in list(s) if v in set(s)))


def handed_back():
    # A small region runs on the interpreter's kernels, which hand an operand back
    # (`x & x` is `x`, `t | 0` is `t`): the carried value is then a list's item. The next,
    # wider run takes the limb loop and must not reuse that item's storage.
    gen = lcg(23)
    xs = [bits(gen, 19900 + 64 * i) for i in range(12)]
    snap = [hex(x) for x in xs]
    w = 0
    for i in bytes(range(len(xs))):
        x = xs[i]
        w = (x & x) | (w ^ w)
    print(digest(w), [hex(x) for x in xs] == snap)


def collapsing():
    # A carried wide value whose next value is small (an immediate, an i128 or a two-limb
    # magnitude) while the loop runs over wide operands: built without allocating once the
    # loop has written the storage it reuses.
    wide = (1 << 3000) - 1
    masks = [wide, (1 << 127) - 1, wide, (1 << 128) - 1, wide, (1 << 62) - 1, wide, 0, wide, (1 << 64) - 1]
    gen = lcg(17)
    k = bits(gen, 2990)
    x = wide
    acc = 0
    for i in bytes(n % len(masks) for n in range(72)):
        y = (x ^ k) & masks[i]
        x = (y + (y << 1) + 5) ^ (k & masks[i])
        acc = acc ^ (x << 3)
    print(digest(x), digest(acc), x == int(str(x)), hash(x) == hash(int(str(x))), type(x).__name__)


def observers():
    import tracemalloc
    gen = lcg(9)
    n = 3000
    valid = (1 << n) - 1
    tbl = [bits(gen, n) for _ in range(2)]
    row0 = bits(gen, n)
    codes = bytes(next(gen) % 2 for _ in range(60))
    first = myers(tbl, valid, row0, codes)
    tracemalloc.start()
    second = myers(tbl, valid, row0, codes)
    tracemalloc.stop()
    third = myers(tbl, valid, row0, codes)
    print(first == second == third, digest(first[0]))


widths()
negatives()
bools_and_subclasses()
floats()
aliasing()
identities()
replayed()
kept_outside()
mid_chain()
kept_by_helpers()
handed_back()
collapsing()
observers()
