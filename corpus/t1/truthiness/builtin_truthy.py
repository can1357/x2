# tier: 1
# features: truthiness, bool
# expect: stdout
for value in [True, -1, 2**70, -0.5, 1j, '0', [0], (False,), {'x': 0}, {0}, range(1), b'0']:
    print(type(value).__name__, bool(value), not value)
