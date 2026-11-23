# tier: 2
# features: attributes, super, jit
# expect: stdout
# A hot method call with a keyword on receivers of several types, one with `__getattr__`
# (whose method load the interpreter stages as a bound method): `self` stays the receiver.
class Base:
    subtypes = []
    def walk(self, out, seen=None, subtypes=None, flag=False):
        out.append(type(self).__name__[0])
        for attr in subtypes or self.subtypes:
            x = getattr(self, attr)
            if x:
                if isinstance(x, Base):
                    x.walk(out, seen, flag=flag)
                else:
                    for s in x:
                        s.walk(out, seen, flag=flag)
class Leaf(Base):
    pass
class Inner(Base):
    pass
class Typedef(Base):
    subtypes = ["base"]
    def __init__(self, base):
        self.base = base
    def __getattr__(self, name):
        return getattr(self.base, name)
class Ptr(Base):
    subtypes = ["base"]
    def __init__(self, base):
        self.base = base
    def walk(self, out, seen=None, flag=False):
        return super().walk(out, seen, flag=True)
class Arg(Base):
    subtypes = ["type"]
    def __init__(self, t):
        self.type = t
class Func(Base):
    def __init__(self, args):
        self.args = args
    def walk(self, out, seen=None, subtypes=None, flag=False):
        return super().walk(out, subtypes=["args"])
leaves = [Leaf() for i in range(5)] + [Typedef(Inner()) for i in range(3)]
def mk(i, depth):
    if depth == 0:
        return leaves[i % len(leaves)]
    if i % 5 == 0:
        return Ptr(mk(i + 1, depth - 1))
    if i % 5 == 1:
        return Func([Arg(mk(i + j, depth - 1)) for j in range(i % 4)])
funcs, counts = [], {}
for i in range(300):
    funcs.append(Func([Arg(mk(i * 7 + j, 2)) for j in range(1 + i % 5)]))
    for f in funcs:
        out = []
        f.walk(out)
        key = "".join(out)
        counts[key] = counts.get(key, 0) + 1
print(len(counts), sum(counts.values()), sorted(counts.items())[:3])
