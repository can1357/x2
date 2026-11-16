# tier: 1
# features: dict, ordering
# expect: stdout
d = {"b": 1, "a": 2, "c": 3}
print(d, list(d), list(d.values()), list(d.items()))
del d["b"]
d["b"] = 4
print(d)
d["a"] = 5
print(d, len(d))
d.update({"z": 0, "a": 6}, y=7)
print(d)
print(d.get("missing"), d.get("missing", -1), d.pop("z"), d.pop("zz", "none"))
print(d.setdefault("a", 100), d.setdefault("new", []), d)
print(d.popitem(), d)
e = {i: i * i for i in range(6) if i % 2}
print(e, 3 in e, 4 in e)
print({1: "int", 1.0: "float", True: "bool"})
merged = {"x": 1} | {"y": 2, "x": 3}
print(merged, dict.fromkeys("abc", 0))
keys = [k for k in {"q": 1, "p": 2}]
print(keys, sorted({"q": 1, "p": 2}))
try:
    d["nope"]
except KeyError as err:
    print("KeyError:", err)
f = dict(zip("xyz", range(3)))
for k in list(f):
    if f[k] == 1:
        del f[k]
print(f, {} == dict(), {"a": 1} == {"a": 1.0})
