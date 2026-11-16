# tier: 1
# features: numbers, int, bigint
# expect: stdout
for n in (-2**80 - 1, -3, 0, 3, 2**46):
    print(n << 3, n >> 3, n >> 100)
