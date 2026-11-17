# tier: 1
# features: py315, frozendict, dict
# expect: stdout
# frozendict accepts the same argument forms as dict.
print(frozendict())
print(frozendict({"a": 1, "b": 2}))
print(frozendict([("x", 1), ("y", 2), ("x", 3)]))
print(frozendict(zip("abc", range(3))))
print(frozendict(one=1, two=2))
print(frozendict({"a": 1}, b=2, a=10))
print(frozendict({}.items()), frozendict(iter([(0, 0)])))
class Pairs:
    def keys(self):
        return ["k1", "k2"]
    def __getitem__(self, key):
        return key.upper()
print(frozendict(Pairs()))
print(frozendict(frozendict(z=26)))
def attempt(*args, **kwargs):
    try:
        print(frozendict(*args, **kwargs))
    except Exception as exc:
        print(type(exc).__name__, exc)
attempt(1)
attempt([1])
attempt([(1, 2, 3)])
attempt(["ab", "c"])
attempt({}, {})
attempt([[[], 1]])
attempt({"k": []})
