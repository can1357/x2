# tier: 1
# features: slicing, slice
# expect: stdout
for s in (slice(None), slice(None, None, -1), slice(-100, 100, 2), slice(100, -100, -2)):
    print(s.start, s.stop, s.step, s.indices(5), s.indices(0))
