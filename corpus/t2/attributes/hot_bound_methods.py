# tier: 2
# features: quickening, bound_methods, keywords
# expect: stdout


class Base:
    def m(self, a=1, b=2):
        return ("base", a, b)


class Child(Base):
    pass


def method_of(obj):
    return obj.m


total = []
for i in range(60):
    total.append(method_of(Child() if i % 2 else Base())(i))
print(total[:3], total[-1])
q = Child()
print(method_of(q).__self__ is q, method_of(q).__func__ is Base.m)
q.m = lambda: "instance"
print(method_of(q)())
Base.m = lambda self, a=5, b=6: ("patched", a, b)
print(method_of(Child())())


class K:
    def kw(self, x, y=10, z=20):
        return (x, y, z)


def keyword_call(obj, i):
    return obj.kw(i, z=i + 1)


k = K()
results = [keyword_call(k, i) for i in range(50)]
print(results[0], results[-1])
k.kw = lambda x, z: ("shadow", x, z)
print(keyword_call(k, 3))
K.kw = lambda self, x, z=0, y=0: ("new", x, y, z)
print(keyword_call(K(), 4))
print([keyword_call(K(), i) for i in range(20)][-1])
try:
    K().kw(1, w=2)
except TypeError as error:
    print("TypeError", error)
