# tier: 1
# features: py315, frozendict, hash, set
# expect: stdout
# frozendicts are hashable, so they work as dict keys and set elements.
table = {frozendict(x=1, y=2): "point", frozendict(): "empty"}
print(table[frozendict(y=2, x=1)], table[frozendict()])
print(table.get(frozendict(x=1)), frozendict(x=1, y=2) in table)
# An equal plain dict is still unhashable, so it cannot look up the key.
try:
    table[{"x": 1, "y": 2}]
except TypeError as exc:
    print("TypeError", exc)
seen = {frozendict(a=1), frozendict(a=1), frozendict(a=1.0), frozendict(a=2)}
print(len(seen), frozendict(a=True) in seen)
print(sorted(seen, key=lambda f: f["a"]))
# Deduplicate records while keeping order.
records = [{"id": 1, "v": "a"}, {"v": "a", "id": 1}, {"id": 2, "v": "b"}]
unique = list(dict.fromkeys(frozendict(r) for r in records))
print(unique)
# Nested as a key inside a frozendict key.
key = frozendict(inner=frozendict(z=0))
print({key: 1}[frozendict(inner=frozendict(z=0))])
# Mutating the source dict does not affect the frozendict.
src = {"m": 1}
frozen = frozendict(src)
src["m"] = 2
print(frozen, src, {frozen: "ok"}[frozendict(m=1)])
