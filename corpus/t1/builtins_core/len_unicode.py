# tier: 1
# features: builtins_core, len
# expect: stdout
print(len('aé😀'), len(b'abc'), len({1: 2}), len(range(5, -2, -2)))
