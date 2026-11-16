# tier: 1
# features: numbers, float, str
# expect: stdout
for s in ("  -1.25 ", "1_000.5", "١٢.٥", "-0", "1e309"):
    print(float(s))
print(float(True), float(2**46))
