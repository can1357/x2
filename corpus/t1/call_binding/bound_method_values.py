# tier: 1
# features: methods, bound_methods
# expect: stdout
class C:
    def m(self, x=1):
        return (type(self).__name__, x)
    @classmethod
    def cm(cls):
        return cls.__name__
    @staticmethod
    def sm(y):
        return y * 2

c = C()
bm = c.m
print(bm(), bm(5), bm.__self__ is c, bm.__func__ is C.m, bm.__name__)
print(c.m == c.m, c.m == C().m, C.cm(), c.cm(), C.sm(2), c.sm(3))
f = C.m
print(f(c, 3))
try:
    f()
except TypeError as error:
    print("TypeError:", error)
methods = [c.m, C.cm, C.sm]
print([type(m).__name__ for m in methods])
c.m = lambda: "instance attr"
print(c.m(), C.m(c))
