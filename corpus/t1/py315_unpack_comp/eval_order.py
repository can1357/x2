# tier: 1
# features: py315, comprehensions, unpacking
# expect: stdout
# Each outer item is fully spliced before the next one is produced.
trace = []
class Loud:
    def __init__(self, name, items):
        self.name, self.items = name, items
    def __iter__(self):
        trace.append(f"iter {self.name}")
        for item in self.items:
            trace.append(f"next {self.name}->{item}")
            yield item
def outer():
    for name, items in [("A", [1, 2]), ("B", []), ("C", [3])]:
        trace.append(f"outer {name}")
        yield Loud(name, items)
print([*x for x in outer()])
print(trace)
trace.clear()
print(sorted({*x for x in outer()}))
print(trace)
trace.clear()
class LoudMap:
    def __init__(self, **kw):
        self.data = kw
    def keys(self):
        trace.append(f"keys {list(self.data)}")
        return list(self.data)
    def __getitem__(self, key):
        trace.append(f"get {key}")
        return self.data[key]
print({**m for m in [LoudMap(a=1), LoudMap(b=2, a=3)]})
print(trace)
