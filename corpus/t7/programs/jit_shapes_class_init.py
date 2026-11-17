# tier: 7
# features: jit, loops, classes
# expect: stdout
# Class instantiation with __init__ (plain, __slots__, subclass, property) inside loops.


class Point:
    def __init__(self, x, y):
        self.x = x
        self.y = y

    def norm1(self):
        return abs(self.x) + abs(self.y)


class Slotted:
    __slots__ = ("a", "b")

    def __init__(self, a, b):
        self.a = a
        self.b = b


class Point3(Point):
    def __init__(self, x, y, z):
        super().__init__(x, y)
        self.z = z

    @property
    def total(self):
        return self.x + self.y + self.z


total = 0
for i in range(3000):
    p = Point(i, -i // 2)
    total += p.norm1()
print(total)

pairs = [Slotted(i, i * i) for i in range(2000)]
print(sum(s.b - s.a for s in pairs))

acc = 0
for i in range(1500):
    q = Point3(i, i + 1, i + 2)
    acc += q.total
print(acc)


class Counter:
    instances = 0

    def __init__(self):
        Counter.instances += 1


for _ in range(1200):
    Counter()
print(Counter.instances)
kinds = 0
for i in range(900):
    obj = Point(i, i) if i % 2 else Point3(i, i, i)
    kinds += obj.norm1() + (obj.z if isinstance(obj, Point3) else 0)
print(kinds)
