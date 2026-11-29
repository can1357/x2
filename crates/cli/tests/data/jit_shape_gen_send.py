# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT: 1487237 [3, 6, "can't send non-None value to a just-started generator"] (244650, (700,))

# `g.__next__()` and `g.send(x)` method calls of Python generators in a hot loop: the
# bodies are inlined (no generic step); exhaustion, a fresh generator sent a value and a
# raise in a body keep the interpreter's answers.
def lcg(seed):
    while True:
        seed = (1103515245 * seed + 12345) % 2147483648
        yield seed


def acc():
    total = 0
    while True:
        total = (total + (yield total)) & 0xFFFF


def steps(n):
    a = lcg(0)
    b = acc()
    b.send(None)
    s = 0
    for i in range(n):
        s += a.__next__() % 1000 - b.send(i) % 7
    return s


def finite(n):
    for i in range(n):
        yield i
    return n


def exhaust():
    out = []
    for k in range(200):
        g = finite(k % 4)
        total = 0
        try:
            while True:
                total += g.__next__()
        except StopIteration as stop:
            out.append(total + stop.value)
    try:
        acc().send(1)
    except TypeError as error:
        out.append(str(error))
    return out[-3:]


def thrower(limit):
    i = 0
    while True:
        if i == limit:
            raise ValueError(i)
        yield i
        i += 1


def raises():
    g = thrower(700)
    s = 0
    try:
        while True:
            s += g.send(None)
    except ValueError as error:
        return s, error.args


print(steps(3000), exhaust(), raises())
