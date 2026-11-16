# tier: 1
# features: numbers, int, float, bool
# expect: stdout
print(hash(1) == hash(1.0) == hash(True))
print(hash(0) == hash(-0.0) == hash(False))
print(hash(-1) == hash(-1.0), hash(2**80) == hash(float(2**80)))
