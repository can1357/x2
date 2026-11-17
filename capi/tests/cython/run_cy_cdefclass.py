import pickle
import sys

sys.path.insert(0, sys.argv[1])
import cy_cdefclass as m

p = m.Point(3, 4, "a")
print(p, p.x, p.y, p.tag, p.label, p.norm2(), len(p), list(p))
p.x = 1.5
print(p, p.scaled(2), p + m.Point(1, 1), p == m.Point(1.5, 4), hash(p) == hash((1.5, 4.0)))
try:
    p.tag = 3
except AttributeError as e:
    print("AttributeError", e)
try:
    p.label = 3
except TypeError as e:
    print("TypeError", e)
try:
    p.x = "no"
except TypeError as e:
    print("TypeError", e)
try:
    p[2]
except IndexError as e:
    print("IndexError", e)
print(p + 1 if False else (p.__add__(1)))
q = pickle.loads(pickle.dumps(p))
print(q, q.label, type(q).__name__, type(q).__module__)
r = m.Point3(1, 2, 2)
print(r, r.norm2(), isinstance(r, m.Point), m.Point3.__mro__[1].__name__, m.total_norm([p, r]))


class Sub(m.Point):
    def norm2(self):
        return -1.0

    def extra(self):
        return self.x * 10


s = Sub(2, 3)
print(s, s.norm2(), s.extra(), m.total_norm([s]), type(s).__mro__[1] is m.Point)
c = m.Counter()
for word in "a b a c b a".split():
    c.add(word)
c.add("z", 5)
print(c.total, c.most_common(), list(c), "a" in c, "q" in c)
print(m.Point.__doc__, m.Point.norm2.__doc__, m.total_norm.__name__, m.__name__)
print(sorted(n for n in dir(m.Point) if not n.startswith("__")))
