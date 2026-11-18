# tier: 7
# features: program, jit, iterators
# expect: stdout
# `map`/`filter` loops whose Python function runs as a frame of the loop (CONT_MAP /
# CONT_FILTER): list, tuple, range, dict and set sources, predicates of several result types,
# a StopIteration raised by the function ending the loop, other exceptions, the loop
# variable after a filter rejects the last items, a loop-carried value, the function
# swapped and redefined mid-loop, generators and closures, and nested map/filter.


def double(x):
    return x * 2


def odd(x):
    return x % 2


def small(x):
    return x < 30


def stopper(x):
    if x == 777:
        raise StopIteration
    return x + 1


def failing(x):
    if x == 1234:
        raise ValueError("bad item", x)
    return x


def none_pred(x):
    if x % 3 == 0:
        return None
    return "yes"


def main():
    total = 0
    prev = 0
    for i in range(300):
        for y in map(double, range(i % 17)):
            total += y + prev
            prev = y & 7
        for y in filter(odd, [i, i + 1, i + 2, i + 3]):
            total += y
        x = -1
        for x in filter(small, range(i % 40)):
            total += x
        total += x
    print("a", total, prev)

    seq = list(range(2000))
    print("b", sum(1 for _ in map(stopper, seq)))
    out = []
    for v in map(stopper, seq):
        out.append(v)
    print("c", len(out), out[-1])

    try:
        for v in map(failing, seq):
            total += v
    except ValueError as e:
        print("d", e.args, total)

    words = {f"k{i}": i for i in range(50)}
    acc = []
    for k in map(str.upper, words):
        acc.append(k)
    for k in map(lambda k: k + "!", words):
        acc.append(k)
    for k in filter(lambda k: words[k] % 7 == 0, words):
        acc.append(k)
    for v in map(lambda kv: kv[1] * 2, words.items()):
        total += v
    for v in filter(lambda v: v > 10, {3, 14, 15, 92, 6}):
        total += v
    print("e", len(acc), acc[-3:], total)

    t = 0
    for v in filter(none_pred, tuple(range(3000))):
        t += 1
    print("f", t)

    def make(scale):
        return lambda v: v * scale

    s = 0
    fns = [make(2), make(3), double]
    for i in range(3000):
        for v in map(fns[i % 3], (1, 2, 3)):
            s += v
    print("g", s)

    def changing(v):
        return v + 1

    s = 0
    for i in range(2000):
        if i == 1000:
            changing.__code__ = (lambda v: v - 1).__code__
        for v in map(changing, [i]):
            s += v
    print("h", s)

    s = 0
    for v in map(double, filter(odd, map(double, range(500)))):
        s += v
    for v in map(double, filter(odd, range(500))):
        s += v
    print("i", s)

    last = None
    for last in filter(lambda v: v < 5, range(4000)):
        pass
    print("j", last)

    def gen(n):
        for v in map(double, range(n)):
            yield v

    print("k", sum(gen(3000)))


main()
