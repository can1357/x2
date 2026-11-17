# tier: 3
# features: py315, frozendict, uncaught
# expect: error: KeyError
# A missing key in a frozendict raises KeyError.
table = frozendict({"a": 1, "b": 2})
print(table["a"], table.get("c"))
print(table["c"])
