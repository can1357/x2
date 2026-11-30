# Sequential float sums of independent quotients and products whose integer parts the trace
# computes (spectral-norm's `u_j / eval_A(i, j)`), over lists of floats, with special values,
# odd and even lengths, negative and overflowing (big int) integer parts. Every result is
# printed as its bits.
import math
import struct


def eval_A(i, j):
    ij = i + j
    return ij * (ij + 1) // 2 + i + 1


def counted(u, i, n):
    t = 0.0
    j = 0
    while j < n:
        t += u[j] / eval_A(i, j)
        j += 1
    return t


def ranged(u, i, n):
    t = 0.0
    for j in range(n):
        t += u[j] / eval_A(j, i)
    return t


def summed(u, i):
    return sum(u_j / eval_A(i, j) for j, u_j in enumerate(u))


def roots(u, n):
    t = 0.0
    j = 0
    while j < n:
        t += u[j] / math.sqrt(j + 1)
        j += 1
    return t


def products(u, i, n):
    t = 0.0
    j = 0
    while j < n:
        t += u[j] * -((i - j) * (i - j))
        j += 1
    return t


def bits(x):
    return struct.pack('<d', x).hex()


specials = [1.0, -0.0, 0.0, math.nan, math.inf, -math.inf, 5e-324, 1e308, -2.5, 3.0, 0.1, -1e-310]
out = []
for n in (0, 1, 2, 3, 7, 64, 65):
    u = [specials[(k // 5) % len(specials)] if k % 5 == 4 else 1 + k / 7 for k in range(n)]
    for i in (0, 3, 2 ** 22, 2 ** 23 + 5, 2 ** 40):
        out += [bits(counted(u, i, n)), bits(ranged(u, i, n)), bits(summed(u, i)), bits(products(u, i, n))]
    out.append(bits(roots(u, n)))
for rnd in range(40):
    u = [1.0] * 200
    u[rnd] = specials[rnd % len(specials)]
    out.append(bits(counted(u, rnd, 200 - rnd % 2)))
print(' '.join(out))
print('reductions ok')
