# tier: 1
# features: numbers, int, float, complex
# expect: stdout
print(abs(-2**100), abs(-3.5), abs(False), abs(-0.0))
print(abs(3 + 4j), abs(-3 - 4j))
