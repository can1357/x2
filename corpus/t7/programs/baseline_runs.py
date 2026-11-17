# tier: 7
# features: program, int, list, dict, set, class, exceptions, settrace
# expect: stdout
# The baseline tier's generic runs (docs/design/baseline-tier.md §17): runs that raise and
# catch in their own frame, native calls that run Python, sys.settrace switched on inside a
# run; and the shift and truth templates at their edges.
import sys


def shifts(values, counts):
    out = []
    for v in values:
        for c in counts:
            try:
                out.append((v << c, v >> c, c << 3, 1000 >> (c & 7)))
            except (ValueError, OverflowError) as error:
                out.append(type(error).__name__)
    return out


def inplace(v):
    v <<= 5
    v >>= 2
    v <<= 40
    v >>= 50
    return v


def nots(values):
    return [(not v, 1 if v else 0) for v in values]


class Truthy:
    def __init__(self, flag):
        self.flag = flag

    def __bool__(self):
        return self.flag


class Sized:
    def __len__(self):
        return 3


def runs(items):
    # Consecutive generic instructions (dict and set building, native calls, string
    # formatting) between templates.
    total = 0
    seen = set()
    for i, item in enumerate(items):
        d = {"a": i, "b": item}
        seen.add(item)
        s = f"{i}-{item}"
        total += len(s) + d["a"] + len(seen)
    return total, sorted(seen)


def raising(items):
    out = []
    for item in items:
        try:
            d = {"k": item}
            v = d[item]
            out.append(("hit", v))
        except KeyError as error:
            names = {str(error)}
            out.append(("miss", sorted(names)))
    return out


def reenter(items):
    # A generic run whose native call runs Python (sorted with a key) and comes back.
    out = []
    for _ in range(3):
        keyed = sorted(items, key=lambda x: -x)
        out.append(tuple(keyed))
        out.append(max(items, key=lambda x: x % 3))
    return out


def traced_part(n):
    total = 0
    for i in range(n):
        d = {"i": i}
        total += d["i"]
        if i == n // 2:
            sys.settrace(tracer)
        s = str(i)
        total += len(s) + helper(i)
    sys.settrace(None)
    return total


events = []


def helper(i):
    return i & 1


def tracer(frame, event, arg):
    events.append((frame.f_code.co_name, event))
    return tracer


class Acc:
    base = 10

    def add(self, x):
        return x + self.base

    @classmethod
    def cls_add(cls, x):
        return x + cls.base

    @staticmethod
    def st(x):
        return x * 3


def calls(n):
    a = Acc()
    bound = a.add
    total = 0
    items = [3, 1, 2]
    out = []
    for i in range(n):
        total += bound(i) + a.cls_add(i) + a.st(i) + a.add(i)
        out.append(items.index(i % 4) if i % 4 in items else -1)
        try:
            items.index(99)
        except ValueError as error:
            total += len(str(error))
    return total, out[:6], items.count(1)


def main():
    print(shifts([0, 1, -1, 5, -7, 2**40, -(2**45), True], [0, 1, 3, 46, 47, 63, 64, 100, -1]))
    print(inplace(3), inplace(-3), inplace(0))
    print(nots([[], [0], (), (1, 2), None, 0, 3, True, False, Truthy(False), Truthy(True), Sized(), "", "x"]))
    print(runs(["x", "y", "x", "z"] * 3))
    print(raising(["k", "j", "k"]))
    print(reenter([5, 3, 9, 1]))
    print(calls(40))
    print(traced_part(10), len(events) > 0, events[:3])


for _ in range(150):
    pass
main()
