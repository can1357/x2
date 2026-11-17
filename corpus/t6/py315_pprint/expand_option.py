# tier: 6
# features: py315, pprint
# expect: stdout
# The new expand=True style puts each element on its own line.
import inspect, pprint
print(inspect.signature(pprint.pprint))
data = {"name": "x", "items": [1, 2, [3, 4]], "meta": {"a": (1, 2)}, "s": {9}}
pprint.pprint(data, expand=True, width=30)
pprint.pprint(data, expand=True, indent=4, width=40)
pprint.pprint([1, [2, [3, []]]], expand=True, width=10)
pprint.pprint(frozendict(k=[1, 2]), expand=True, width=10)
pprint.pprint((1,), expand=True, width=3)
try:
    pprint.PrettyPrinter(compact=True, expand=True)
except ValueError as exc:
    print("ValueError", exc)
print(pprint.pformat({"short": 1}, expand=True))
