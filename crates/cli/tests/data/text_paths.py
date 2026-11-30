import bisect
import io
import sys


def table(n):
    return [i / n for i in range(1, n + 1)]


def searches(seq, left):
    find = bisect.bisect_left if left else bisect.bisect
    seed = 42
    total = 0
    for _ in range(1500):
        seed = (seed * 3877 + 29573) % 139968
        total += find(seq, seed / 139968.0)
    return total


for n in (1, 2, 4, 15):
    probs = table(n)
    print(n, [searches(seq, left) for seq in (probs, tuple(probs)) for left in (False, True)])


def unstable():
    seq = [0.25, 0.5, 0.75, 1.0]
    hits = errors = 0
    for i in range(3000):
        if i == 2000:
            seq[3] = 1
        if i == 2500:
            seq[3] = "z"
        try:
            hits += bisect.bisect(seq, (i % 9) / 8)
        except TypeError:
            errors += 1
    return hits, errors


print(unstable())


def edges():
    nan = float("nan")
    seq = [0.0, 1.0, 1.0, nan, 2.0]
    total = 0
    for i in range(2000):
        x = (nan, -0.0, 1.0, 5.0, float("inf"))[i % 5]
        total += bisect.bisect(seq, x) * 7 + bisect.bisect_left(seq, x)
        total += bisect.bisect([], x) + bisect.bisect_left((), x)
    return total


print(edges())


def joins(n):
    jn = "".join
    dash = "-".join
    chars = "acgtBDHKMNRSVWY"
    total = 0
    last = ""
    for j in range(n):
        parts = [chars[(i * 7 + j) % 15] for i in range(60)]
        last = jn(parts)
        total += len(last) + len(dash(parts)) + len(",".join(tuple(parts)))
        total += len("".join(last)) + len(jn(c for c in parts[:9]))
        total += len("\u00e9".join(parts[:10])) + len("".join(["ab", "\u20ac", ""] * 5))
    return total, last, dash(parts[:12])


print(joins(1500))


def bad_join(n):
    jn = "".join
    errors = []
    for j in range(n):
        parts = ["a"] * 20
        if j >= n - 2:
            parts[7] = 7
        try:
            jn(parts)
        except TypeError as error:
            errors.append(str(error))
    return errors


print(bad_join(1500))


class Text(str):
    pass


def sub_join(n):
    sep = Text("+")
    part = Text("c")
    only = [Text("only")]
    total = 0
    for _ in range(n):
        joined = sep.join(["ab", part, "d"] * 4)
        total += len(joined) + (type(joined) is str)
        total += type("".join(only)) is str
    return total


print(sub_join(1500))


def gen_random(ia=3877, ic=29573, im=139968):
    seed = 42
    imf = float(im)
    while 1:
        seed = (seed * ia + ic) % im
        yield seed / imf


Random = gen_random()


def random_lines(probs, chars, n):
    width = 60
    r = range(width)
    step = Random.__next__
    find = bisect.bisect
    jn = "".join
    for _ in range(n // width):
        print(jn([chars[find(probs, step())] for i in r]))
    if n % width:
        print(jn([chars[find(probs, step())] for i in range(n % width)]))


random_lines(table(15), "acgtBDHKMNRSVWY", 60 * 1200 + 17)
random_lines(tuple(table(4)), ["a", "c", "g", "t"], 60 * 1200 + 1)


def prints(n):
    for j in range(n):
        print("ab" * (j % 5))
    for j in range(n):
        print(j if j % 300 == 0 else "n")
    for j in range(n):
        print("\u00e9" if j % 300 == 0 else "u", file=sys.stdout)
    for j in range(n):
        print(j % 3, "\u00e9" if j % 400 == 0 else "e", sep="-", end=";\n")
    for j in range(n):
        print(j, "s", -j, j / 8, j % 2 == 0, None, sep="\t")
    sink = io.StringIO()
    for j in range(n):
        print(j, j * 0.5, "x" if j % 500 else "\u00e9", file=sink, end="|")
    print(len(sink.getvalue()), sink.getvalue()[-60:])


prints(1500)

calls = []


def shadow(text):
    calls.append(text)
    return len(text)


out = sys.stdout
out.write = shadow
for j in range(1500):
    print("hidden", j)
del out.write
print(len(calls), calls[:4])
out.extra = 1
for j in range(1500):
    print(j % 4)
print("done")
