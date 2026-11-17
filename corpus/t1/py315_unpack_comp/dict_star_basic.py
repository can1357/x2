# tier: 1
# features: py315, comprehensions, unpacking, dict
# expect: stdout
# PEP 798: '**' in a dict comprehension merges each mapping in turn.
layers = [{"a": 1, "b": 2}, {}, {"b": 20, "c": 30}, {"a": 100}]
merged = {**layer for layer in layers}
print(merged)
# Later mappings win, but a key keeps its first insertion position.
print(list(merged))
manual = {}
for layer in layers:
    manual.update(layer)
print(merged == manual, list(manual) == list(merged))
print({**d for d in []})
# Any mapping works: frozendict, dict views are not mappings.
print({**m for m in [frozendict(x=1), {"y": 2}]})
class Keys:
    def keys(self):
        return ["p", "q"]
    def __getitem__(self, key):
        return key * 2
print({**k for k in [Keys(), {"q": 0}]})
# Conditions filter the mappings.
print({**layer for layer in layers if "b" in layer})
# Comprehension variable does not leak.
layer = "outer"
{**layer for layer in layers}
print(layer)
