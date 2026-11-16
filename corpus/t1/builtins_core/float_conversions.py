# tier: 1
# features: builtins_core, float
# expect: stdout
print(float('  -1.25 '), float(2**46), float(True), float())
print(float('1_000.5'))
