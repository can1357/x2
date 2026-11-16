# tier: 1
# features: builtins_core, isinstance
# expect: stdout
print(isinstance(1, (int, 42)))
try:
    print(isinstance('x', (int, 42)))
except TypeError as e:
    print(type(e).__name__)
