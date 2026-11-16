# tier: 2
# features: slots
# expect: stdout
class C: __slots__ = ('x',)
c = C(); d = C.x; d.__set__(c, 7)
print(d.__get__(c, C)); d.__delete__(c); print(hasattr(c, 'x'))
