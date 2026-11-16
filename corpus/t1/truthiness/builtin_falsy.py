# tier: 1
# features: truthiness, bool
# expect: stdout
for value in [None, False, 0, 0.0, -0.0, 0j, '', [], (), {}, set(), frozenset(), range(0), b'', bytearray()]:
    print(type(value).__name__, bool(value), not value)
