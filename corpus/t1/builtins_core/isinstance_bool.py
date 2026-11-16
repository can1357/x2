# tier: 1
# features: builtins_core, isinstance
# expect: stdout
print(isinstance(True, int), isinstance(True, bool), isinstance(1, bool))
print(isinstance('x', (int, str)), isinstance([], (tuple, dict)))
