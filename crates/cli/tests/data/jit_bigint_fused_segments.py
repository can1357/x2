# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT: myers 0 2591087206
# STDOUT: mixed 0 3407222521
# STDOUT: narrow 0 3190500665
# STDOUT: myers 1 1581113962
# STDOUT: mixed 1 1700720284
# STDOUT: narrow 1 3484070038
# STDOUT: myers 2 4121478386
# STDOUT: mixed 2 291310296
# STDOUT: narrow 2 3686955488
# STDOUT: myers 3 3492097966
# STDOUT: mixed 3 1052849036
# STDOUT: narrow 3 1537154443
# STDOUT: myers 4 1406320520
# STDOUT: mixed 4 2356140158
# STDOUT: narrow 4 4088568973
# STDOUT: myers 5 2467289869
# STDOUT: mixed 5 3998316386
# STDOUT: narrow 5 2566618797
# Fused regions whose operands differ in width from one run to the next: each operand shorter
# than the limb loop (zero, one limb, negative ones extended with ones, several of the same
# length, in every order) switches to its sign extension inside the one kernel call.
import random
import zlib

R = random.Random(7)
WIDTHS = [0, 1, 63, 64, 65, 129, 130, 190, 191, 192, 193, 256, 640, 1000, 3000]


def value(bits):
    if bits == 0:
        return 0
    v = R.getrandbits(bits) | (1 << (bits - 1))
    return -v if R.random() < 0.35 else v


def operands(n):
    return [value(R.choice(WIDTHS)) for _ in range(n)]


def myers(eqs, vms, r0s):
    pv, mv, out = vms[0], 0, []
    for i in range(len(eqs)):
        eq, vm, r0 = eqs[i], vms[i], r0s[i]
        xv = eq | mv
        xh = (((eq & pv) + pv) ^ pv) | eq
        ph = ((mv | ((xh | pv) ^ vm)) << 1) | r0
        mh = (pv & xh) << 1
        pv = (mh | ((xv | ph) ^ vm)) & vm
        mv = ph & xv
        out.append((xv, xh, ph, mh))
    return pv, mv, out


def mixed(a, b, c):
    x, out = a[0], []
    for i in range(len(a)):
        t = ((x - b[i]) << 5) + (c[i] ^ a[i])
        x = (t & b[i]) - (x | c[i])
        out.append(t)
    return x, out


def narrow(a, b):
    acc, out = 0, []
    for i in range(len(a)):
        acc = (acc ^ a[i]) & b[i]
        out.append((acc + a[i]) | b[i])
    return acc, out


def check(result):
    return zlib.crc32(repr(result).encode())


for case in range(6):
    n = 40
    eqs, vms, r0s = operands(n), operands(n), operands(n)
    print("myers", case, check(myers(eqs, vms, r0s)))
    a, b, c = operands(n), operands(n), operands(n)
    print("mixed", case, check(mixed(a, b, c)))
    small = [R.getrandbits(R.choice([129, 140, 160, 190])) for _ in range(2 * n)]
    print("narrow", case, check(narrow(small[:n], small[n:])))
