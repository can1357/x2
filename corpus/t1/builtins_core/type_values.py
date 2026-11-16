# tier: 1
# features: builtins_core, type
# expect: stdout
for x in [None, True, 1, 1.0, 'x', [], (), {}, set()]:
    print(type(x).__name__)
