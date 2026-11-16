# tier: 1
# features: tuples, tuple, dict
# expect: stdout
d = {(1, (2, 3)): "value"}
print(d[(True, (2.0, 3))])
print(hash((1, 2)) == hash((True, 2.0)))
