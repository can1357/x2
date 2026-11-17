# tier: 7
# features: program, jit, gc, classes
# expect: stdout
# Instances built by an inlined `__init__` and small lists in hot loops: under `--jit=on`
# escaping ones are allocated inline from the size-class cursor (falling back to the helper
# when it runs dry), temporaries sink and are materialised at the exits that restore them,
# halfway through an `__init__` included. The objects must keep their attributes, their
# lazily created `__dict__` and identity semantics.


class Vec:
    def __init__(self, x, y, z):
        self.x = x
        self.y = y
        self.z = z

    def __add__(self, other):
        return Vec(self.x + other.x, self.y + other.y, self.z + other.z)

    def scale(self, k):
        return Vec(self.x * k, self.y * k, self.z * k)

    def dot(self, other):
        return self.x * other.x + self.y * other.y + self.z * other.z


class Pair:
    def __init__(self, a, b):
        self.a = a
        if a % 5 == 2:
            self.flag = True
        self.b = b


class Slotted:
    __slots__ = ("p", "q")

    def __init__(self, p, q):
        self.p = p
        self.q = q


class Late:
    pass


def temporaries(n):
    acc = 0.0
    base = Vec(1.0, 2.0, 3.0)
    for i in range(n):
        v = base + Vec(i, i * 0.5, -i)
        w = v.scale(0.25)
        if i % 9 == 4:
            acc += w.x
        acc += w.dot(base)
    return acc


def escaping(n):
    kept = []
    for i in range(n):
        kept.append(Pair(i, i * i))
    flagged = sum(1 for p in kept if hasattr(p, "flag"))
    total = sum(p.a + p.b for p in kept)
    keys = sorted(kept[2].__dict__)
    return flagged, total, keys


def slotted(n):
    s = 0
    last = None
    for i in range(n):
        last = Slotted(i, -i)
        s += last.p - last.q
    return s, last.p, last.q


def late_attributes(n):
    out = []
    for i in range(n):
        obj = Late()
        if i % 3 == 0:
            obj.tag = i
        out.append(obj)
    tagged = [o.tag for o in out if "tag" in o.__dict__]
    return len(tagged), sum(tagged), len(out[1].__dict__)


def small_lists(n):
    rows = []
    s = 0
    for i in range(n):
        row = [i, i + 1, i + 2]
        empty = []
        empty.append(i)
        s += row[2] - row[0] + len(empty)
        if i % 4 == 0:
            rows.append(row)
    return s, len(rows), rows[-1]


def identity(n):
    kept = []
    distinct = 0
    for i in range(n):
        p = Vec(i, i, i)
        q = Vec(i, i, i)
        if p is not q:
            distinct += 1
        if i % 50 == 0:
            kept.append(p)
    same = sum(1 for k, p in enumerate(kept) if p.x == 50 * k and type(p) is Vec)
    return distinct, same, len(kept)


for n in (10, 500, 4000):
    print("temporaries", n, round(temporaries(n), 6))
    print("escaping", n, escaping(n))
    print("slotted", n, slotted(n))
    print("late", n, late_attributes(n))
    print("lists", n, small_lists(n))
    print("identity", n, identity(n))
