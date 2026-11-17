# tier: 1
# features: py315, comprehensions, unpacking, dict
# expect: stdout
# Dict-unpacking comprehensions keep first-insertion order and last value.
configs = [
    {"host": "a", "port": 1},
    {"debug": True},
    {"port": 2, "host": "b"},
    {"debug": False, "extra": None},
]
result = {**c for c in configs}
print(result)
print(list(result.items()))
# Keys equal across types merge (1 == 1.0 == True), keeping the first key object.
print({**m for m in [{1: "int"}, {1.0: "float"}, {True: "bool"}]})
# Only mappings yielded by the condition contribute.
print({**c for c in configs if "host" in c})
# Values are not copied.
shared = []
out = {**m for m in [{"s": shared}]}
print(out["s"] is shared)
# Large number of merges.
many = {**{i % 7: i} for i in range(100)}
print(many)
# Equivalent explicit spelling with | over an accumulator.
acc = {}
for c in configs:
    acc = acc | c
print(acc == result)
