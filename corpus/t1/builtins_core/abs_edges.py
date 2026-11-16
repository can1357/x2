# tier: 1
# features: builtins_core, abs
# expect: stdout
print(abs(-2**80), abs(-0.0), abs(True), abs(3+4j))
