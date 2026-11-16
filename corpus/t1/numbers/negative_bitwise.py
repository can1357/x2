# tier: 1
# features: numbers, int, bigint
# expect: stdout
for n in (-2**80, -5, -1, 0, 7):
    print(n & 7, n | 7, n ^ 7, ~n, ~~n)
