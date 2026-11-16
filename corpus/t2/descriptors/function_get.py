# tier: 2
# features: descriptors, descriptor
# expect: stdout
class C:
    def f(self, x): return x + 1
c = C(); bound = C.f.__get__(c, C)
print(bound(4), bound.__self__ is c, C.f.__get__(None, C) is C.f)
