# tier: 1
# features: numbers, int, float
# expect: stdout
for x in (2**46, 2**80):
    print(x + 0.5, x / 2, x // 2.0, x % 3.0)
print(type(1 + 2.0).__name__, type(True + 1).__name__)
