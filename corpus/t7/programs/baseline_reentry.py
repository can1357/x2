# tier: 7
# features: program, int, str, list, class, closures, generators, exceptions
# expect: stdout
# The baseline tier's re-entry points and generator code (docs/design/baseline-tier.md §17):
# interpreted callees returning into compiled callers (also through `__init__` and a raise),
# compiled generators driven by `for`, `yield from`, `send`, `throw`, `close` and native
# consumers, closure cells (one left empty), and string equality at its edges.


def interpreted_callee(x):
    # Generic-heavy, so it may stay interpreted while its callers are compiled.
    d = {"a": x}
    s = {x, x + 1}
    t = (x, *s)
    return len(d) + len(t) + sum(s)


class Box:
    def __init__(self, v):
        self.v = {"v": v}["v"]


def caller(n):
    total = 0
    for i in range(n):
        total += interpreted_callee(i)
        total += Box(i).v
        try:
            if i % 97 == 0:
                interpreted_callee(None)
        except TypeError:
            total += 1
    return total


def numbers(n):
    for i in range(n):
        yield i * 3


def chain(n):
    yield from numbers(n)
    yield from (n, n + 1)
    return n


def echo():
    received = []
    try:
        while True:
            value = yield len(received)
            received.append(value)
    except KeyError as error:
        received.append(("thrown", error.args))
    finally:
        received.append("closed")
    yield received


def generators(n):
    out = 0
    for value in chain(n):
        out += value
    out += sum(x * 2 for x in numbers(n) if x % 2)
    gen = echo()
    next(gen)
    for i in range(5):
        out += gen.send(i)
    log = gen.throw(KeyError("k"))
    gen.close()
    return out, log


def make_counter(start):
    count = start

    def bump(step):
        nonlocal count
        count += step
        return count

    return bump


def cells(n):
    bump = make_counter(10)
    total = 0
    for i in range(n):
        total += bump(i)
    return total


def unbound():
    def inner():
        return late

    try:
        inner()
    except NameError as error:
        result = type(error).__name__
    late = 1
    return result, inner()


def equality(words, probes):
    hits = []
    for word in words:
        for probe in probes:
            if word == probe:
                hits.append((word, probe))
            if word != probe and type(probe) is str and len(word) == len(probe) == 1:
                hits.append(ord(word) - ord(probe))
    return hits


class S(str):
    def __eq__(self, other):
        return True

    __hash__ = str.__hash__


def main():
    for _ in range(3):
        print(caller(300))
        print(generators(200))
        print(cells(200))
        print(unbound())
    words = ["a", "b", "é", "ab", "", "\u4e2d", "ba", "a" * 20, "b" + "a" * 19, "".join(["a", "b"])]
    probes = ["a", "é", "ab", "", "\u4e2d", "a" * 20, S("zz"), 1, None]
    for _ in range(150):
        hits = equality(words, probes)
    print(len(hits), hits[:12])


main()
