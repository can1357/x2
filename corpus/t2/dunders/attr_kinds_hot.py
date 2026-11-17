# tier: 2
# features: attributes, slots, jit
# expect: stdout
# Hot attribute reads (inline values, __slots__) whose kind changes under the trace.


class Big(int):
    pass


class P:
    def __init__(self, x, y):
        self.x = x
        self.y = y


class S:
    __slots__ = ("x", "y")
    __init__ = P.__init__


def total(points):
    acc = 0.0
    for p in points:
        acc += p.x * 2 + p.y
    return acc


def describe(points):
    return [(type(p.x).__name__, p.x) for p in points]


for cls in (P, S):
    points = [cls(i * 0.5, i) for i in range(300)]
    print(cls.__name__, total(points))
    points[150].x = 3
    points[151].x = True
    points[152].x = Big(5)
    points[153].x = 2 ** 70
    print(cls.__name__, total(points))
    points[154].x = None
    try:
        total(points)
    except TypeError as e:
        print(type(e).__name__, e)
    points[154].x = -0.0
    del points[200].x
    try:
        total(points)
    except AttributeError as e:
        print(type(e).__name__, e)
    points[200].x = float("nan")
    print(describe(points)[148:156], describe(points)[200])
    ints = [cls(i, i) for i in range(300)]
    print(cls.__name__, sum(p.x + p.y for p in ints))
    ints[100].x = 1.25
    print(cls.__name__, sum(p.x + p.y for p in ints), describe(ints)[99:102])
