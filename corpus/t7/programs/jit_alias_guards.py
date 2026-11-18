# tier: 7
# features: program, jit, float, attributes, list
# expect: stdout
# Loads forwarded past stores into other objects under identity guards (two refs the
# recording saw hold different objects), with the refs later naming one object: instance
# attributes, list items, a pair that alternates between distinct and the same; and long
# straight-line float code with calls, whose many short-lived values share spill slots.
import math


class P:
    def __init__(self, x, v):
        self.x = x
        self.v = v
        self.m = 1.5


def pull(a, b, steps, dt):
    for _ in range(steps):
        d = a.x - b.x
        a.v -= d * b.m * dt
        b.v += d * a.m * dt
        a.x += a.v * dt
        b.x += b.v * dt
        a.v -= (a.x - b.x) * dt
    return a.x, a.v, b.x, b.v


def shift(p, q, steps):
    for i in range(steps):
        p[0] += q[1]
        q[1] -= p[0] * 0.25
        p[2] = p[0] + q[2]
        q[0] += p[2] * 0.5
    return p, q


def mixed(objects, rounds):
    total = 0.0
    for r in range(rounds):
        a = objects[r % 3]
        b = objects[(r * r + 1) % 3]
        a.x += 1.0
        b.x *= 0.5
        total += a.x - b.x
        a.v = b.v + a.x
    return total, [(o.x, o.v) for o in objects]


def wide(seed, steps):
    x = seed
    out = 0.0
    for _ in range(steps):
        a = x + 1.0
        b = a * 1.5 + x
        c = math.sqrt(b * b + 1.0)
        d = a - c
        e = math.sqrt(d * d + b)
        f = e * 0.5 + a
        g = math.sqrt(f + c * c)
        h = g - d + e
        i = math.sqrt(h * h + f * f)
        j = i * 0.25 + g
        k = math.sqrt(j + a * b)
        l = k - c + i
        m = math.sqrt(l * l + 2.0)
        n = m + j - h
        o = math.sqrt(n * n + k)
        out += a + b + c + d + e + f + g + h + i + j + k + l + m + n + o
        x = (x + o * 1e-3) % 7.0
    return out, x


p, q = P(1.0, 0.0), P(-2.0, 0.5)
print('pull', tuple(round(v, 9) for v in pull(p, q, 3000, 0.001)))
# The same object twice, in the loop the trace above was made for.
print('pull same', tuple(round(v, 9) for v in pull(p, p, 300, 0.001)))
print('pull', tuple(round(v, 9) for v in pull(q, p, 3000, 0.001)))
u, w = [1.0, 2.0, 3.0], [0.5, 0.25, 0.125]
print('shift', [[round(v, 6) for v in l] for l in shift(u, w, 400)])
z = [1.0, 0.5, 0.25]
print('shift same', [[round(v, 6) for v in l] for l in shift(z, z, 40)])
print('shift', [[round(v, 6) for v in l] for l in shift([2.0, 1.0, 0.5], [0.1, 0.2, 0.3], 300)])
objects = [P(1.0, 0.0), P(2.0, 1.0), P(3.0, 2.0)]
total, state = mixed(objects, 6000)
print('mixed', round(total, 6), [(round(x, 6), round(v, 6)) for x, v in state])
out, x = wide(0.25, 5000)
print('wide', round(out, 6), round(x, 9))
