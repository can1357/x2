# tier: 3
# features: py315, comprehensions, unpacking, uncaught
# expect: error: TypeError
# A dict-unpacking comprehension over a non-mapping element fails.
parts = [{"a": 1}, [("b", 2)]]
print({**p for p in parts[:1]})
print({**p for p in parts})
