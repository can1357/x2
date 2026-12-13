# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
# STDOUT: 0xa53f52dd3da4c63aaf07f87135ce83a2d8a6c7a9f77a8f3e483f4293208d11f8
# STDOUT: 0x2dc85cec7bd54637a3cebeb4a645a9e40ccc304284d3f7c942256c1bdd951937
# STDOUT: 14223
# STDOUT: 0x249000000000000000000000000000000249249249249249249249249249249000000000000000000002492492492492492492492492492490000000000000000000024924924924b22d0d5a7a3e73b64fd60094b9ff6b44b1fca36a254a
# STDOUT: [(4045, 42, 4096, 18446744073678094335), (16333, 42, 16384, 18446744073678094335), (19949, 42, 20000, 18446744073678094335)]
# STDOUT: ([-3, 'TypeError', 'TypeError'], [1, 'TypeError', 'TypeError'], [4074071952668972172536891376818756322102936787331872501272280898708762599526673412366819443, 'ValueError', 'ValueError', 'TypeError'])

def make_edges():
    return [
        0, 1, -1, 2, -2,
        (1 << 46) - 1, (1 << 46), -(1 << 46),
        (1 << 64) - 1, (1 << 64), -(1 << 64), -(1 << 64) - 1,
        (1 << 127) - 1, (1 << 127), -(1 << 127), -(1 << 127) - 1,
        (1 << 128) - 1, (1 << 128), -(1 << 128),
        (1 << 256) - 1, -(1 << 256),
        (1 << 750) - 1, -(1 << 750),
        (1 << 1024) - 1, -(1 << 1024),
        (1 << 1088) - 1, -(1 << 1088),
        3 << 192, -(3 << 192),
    ]


def exercise_bitwise(vals):
    mask = (1 << 256) - 1
    acc = 0
    for a in vals:
        for b in vals:
            t1 = a & b
            t2 = a | b
            t3 = a ^ b
            t4 = a + b
            t5 = a - b
            t6 = a | ~b
            t7 = ~b | a
            t8 = a & ~b
            t9 = ~b & a
            acc = (acc * 131 + (t1 ^ t2 ^ t3 ^ t4 ^ t5 ^ t6 ^ t7 ^ t8 ^ t9)) & mask
    return acc


def exercise_shift_or(vals):
    mask = (1 << 256) - 1
    acc = 0
    for x in vals:
        for k in (0, 1, 2, 7, 63, 64, 65):
            for y in (0, 1, 3, -1, 1 << 70):
                s1 = (x << k) | y
                s2 = y | (x << k)
                s3 = x >> k
                acc = (acc * 131 + (s1 ^ s2 ^ s3)) & mask
    return acc


def exercise_unary_and_bit_count(vals):
    total = 0
    for x in vals:
        total += (~x).bit_count() + (-x).bit_count() + abs(x).bit_count() + x.bit_count()
    return total


def exercise_hot_medium():
    mask = (1 << 750) - 1
    pv = mask
    mv = (1 << 200) | 0x5555_5555_5555_5555
    eq = (1 << 740) | (1 << 500) | (1 << 300) | (1 << 100) | 0x123456789abcdef
    acc = 0
    for i in range(40):
        xv = eq | mv
        xh = (((eq & pv) + pv) ^ pv) | eq
        ph = (mv | ~(xh | pv)) << 1 | 1
        mh = (pv & xh) << 1
        pv = (mh | ~(xv | ph)) & mask
        mv = ph & xv
        cl = pv & ~eq
        acc ^= pv ^ mv ^ cl
        eq = ((eq << 3) | (i & 7)) & mask
    return acc


def exercise_hot_wide():
    # Exercises inline wide magnitudes (>1024 bits, up to 20000 bits), single-pass
    # (x << k) | wide_mask, and in-place reuse of dead intermediates without aliasing inputs.
    results = []
    for width in (4096, 16384, 20000):
        valid_mask = ((1 << width) - 1) ^ (1 << (width // 2))
        row0_mask = 1 | (1 << (width // 2 + 1))
        vm_copy = int(hex(valid_mask), 16)
        r0_copy = int(hex(row0_mask), 16)
        tbl = [0] * 8
        for idx in range(1, 8):
            v = ((1 << (width - 13 * idx)) - 1) ^ (0x5555_5555_5555_5555 << (64 * idx))
            tbl[idx] = v & valid_mask
        tbl_copies = [int(hex(x), 16) for x in tbl]
        pv = valid_mask
        mv = 0
        for step in range(25):
            eq = tbl[step & 7]
            xv = eq | mv
            xh = (((eq & pv) + pv) ^ pv) | eq
            ph = ((mv | ((xh | pv) ^ valid_mask)) << 1) | row0_mask
            mh = (pv & xh) << 1
            pv = (mh | ((xv | ph) ^ valid_mask)) & valid_mask
            mv = ph & xv
        assert valid_mask == vm_copy and row0_mask == r0_copy
        assert all(a == b for a, b in zip(tbl, tbl_copies))
        results.append((pv.bit_count(), mv.bit_count(), pv.bit_length(), (pv ^ mv) & ((1 << 64) - 1)))
    return results


def exercise_replay():
    big = (1 << 300) + 12345
    orn_res = []
    for a, b in [(big, big + 1)] * 12 + [(big, 1.5), (1.5, big)]:
        try:
            orn_res.append(a | ~b)
        except TypeError:
            orn_res.append("TypeError")
    andn_res = []
    for a, b in [(big, big + 1)] * 12 + [(big, 1.5), (1.5, big)]:
        try:
            andn_res.append(a & ~b)
        except TypeError:
            andn_res.append("TypeError")
    shl_res = []
    for x, k, y in [(big, 1, 1)] * 12 + [(big, -1, 1), (0, -1, 1), (big, 1, "x")]:
        try:
            shl_res.append((x << k) | y)
        except (TypeError, ValueError) as exc:
            shl_res.append(type(exc).__name__)
    return orn_res[-3:], andn_res[-3:], shl_res[-4:]


vals = make_edges()
print(hex(exercise_bitwise(vals)))
print(hex(exercise_shift_or(vals)))
print(exercise_unary_and_bit_count(vals))
print(hex(exercise_hot_medium()))
print(exercise_hot_wide())
print(exercise_replay())
